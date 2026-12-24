//! Port of senpi `packages/coding-agent/src/modes/rpc/host-socket-bind.ts`.
//!
//! Where a socket host listens and how it binds: the `--listen` address forms and the owned bind
//! (publishing into `socket_path` via `hard_link` from a private 0700 bind scratch directory so
//! symlink races and `bind(2)` link following on POSIX are refused, `#5319`).

#[cfg(unix)]
use crate::socket_ownership::{
    BIND_SCRATCH_INFIX, BIND_SCRATCH_SOCKET, MAX_SOCKET_PATH_BYTES, SocketFileIdentity,
};
use std::path::{Path, PathBuf};

pub const ALIAS_PREFIX: &str = "senpi-bind-";
pub const ALIAS_LINK: &str = "d";
/// The alias owner record `{ pid, processStartTime, createdAt }` the alias reaper proves the owner dead by.
pub const ALIAS_OWNER: &str = ".owner";
const SHORT_TEMP_ROOT: &str = "/tmp";
#[cfg(unix)]
const FRESH_DIR_ATTEMPTS: usize = 8;

/// senpi `resolveSocketPath`: expands `unix://` / `unix://...` `--listen` values.
pub fn resolve_socket_path(value: &str, agent_dir: &Path) -> String {
    let Some(path) = value.strip_prefix("unix://") else {
        return value.to_owned();
    };
    if path.is_empty() {
        return agent_dir
            .join("rpc")
            .join("rpc.sock")
            .to_string_lossy()
            .into_owned();
    }
    match path.strip_prefix('@') {
        Some(abstract_name) if cfg!(target_os = "linux") => format!("\0{abstract_name}"),
        _ => path.to_owned(),
    }
}

pub fn format_socket_address(socket_path: &str) -> String {
    if let Some(abstract_name) = socket_path.strip_prefix('\0') {
        format!("unix://@{abstract_name}")
    } else {
        format!("unix://{socket_path}")
    }
}

/// The roots a long-path bind may place its alias in, in preference order (also what the alias reaper scans).
pub fn bind_alias_roots() -> Vec<PathBuf> {
    vec![std::env::temp_dir(), PathBuf::from(SHORT_TEMP_ROOT)]
}

/// Exported for tests: checks whether a root directory's ownership & mode prevent another user from
/// renaming our bind alias away (owned by us or root, and sticky `0o1000` or not group/other writable).
pub fn root_mode_is_guarded(mode: u32, uid: u32, self_uid: Option<u32>) -> bool {
    let owned_by_us_or_root = uid == 0 || self_uid.is_some_and(|self_id| uid == self_id);
    owned_by_us_or_root && ((mode & 0o1000) != 0 || (mode & 0o022) == 0)
}

#[cfg(unix)]
fn guarded_root(root: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let Ok(meta) = std::fs::metadata(root) else {
        return false;
    };
    if !meta.is_dir() {
        return false;
    }
    let self_uid = rustix::process::getuid().as_raw();
    root_mode_is_guarded(meta.mode(), meta.uid(), Some(self_uid))
}

#[cfg(unix)]
fn alias_root() -> std::io::Result<PathBuf> {
    let mut tried = Vec::new();
    for root in bind_alias_roots() {
        let longest = root
            .join(format!("{ALIAS_PREFIX}XXXXXX"))
            .join(ALIAS_LINK)
            .join(BIND_SCRATCH_SOCKET);
        let fits = longest.to_string_lossy().len() <= MAX_SOCKET_PATH_BYTES;
        if fits && guarded_root(&root) {
            return Ok(root);
        }
        tried.push(root.display().to_string());
    }
    Err(std::io::Error::other(format!(
        "bind_alias_unavailable: no short temp root is sticky or private to this user ({}); set TMPDIR to one",
        tried.join(", ")
    )))
}

/// The random end of a temporary name, as `mkdtemp` makes it: 6 letters and digits. A Unix socket's path has room for
/// little more.
#[cfg(unix)]
pub(crate) fn random_suffix() -> String {
    const ALPHABET: &[u8; 62] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
    // The first 6 bytes of a version 4 uuid are all random.
    uuid::Uuid::new_v4().as_bytes()[..6]
        .iter()
        .map(|byte| char::from(ALPHABET[usize::from(*byte) % ALPHABET.len()]))
        .collect()
}

/// Creates a 0700 directory that did not exist, under the first of the names `name` makes that is free.
#[cfg(unix)]
pub(crate) fn create_fresh_private_dir(name: impl Fn() -> PathBuf) -> std::io::Result<PathBuf> {
    use std::os::unix::fs::DirBuilderExt;
    let mut attempt = 1;
    loop {
        let candidate = name();
        match std::fs::DirBuilder::new().mode(0o700).create(&candidate) {
            Ok(()) => return Ok(candidate),
            Err(error)
                if error.kind() == std::io::ErrorKind::AlreadyExists
                    && attempt < FRESH_DIR_ATTEMPTS =>
            {
                attempt += 1;
            }
            Err(error) => return Err(error),
        }
    }
}

/// `<socket_path>.bind-<hex>`: beside the endpoint, so that `link(2)` can publish from it, and named after it, so that
/// `host gc` reclaims one a crash left. Absolute, because the alias links to it and `lsof` matches absolute names only.
#[cfg(unix)]
fn make_bind_dir(socket_path: &str) -> std::io::Result<PathBuf> {
    let endpoint = std::path::absolute(socket_path)?;
    create_fresh_private_dir(|| {
        let random = uuid::Uuid::new_v4().simple().to_string();
        let mut name = endpoint.clone().into_os_string();
        name.push(format!("{BIND_SCRATCH_INFIX}{}", &random[..12]));
        PathBuf::from(name)
    })
}

/// Holds the entry at `socket_path` through a bind folder of its own; `None` when there is none. While it is held no other
/// socket can get its identity.
#[cfg(unix)]
pub(crate) fn pin_socket_entry(
    socket_path: &str,
) -> std::io::Result<Option<maho_support::pinned_entry::PinnedEntry>> {
    maho_support::pinned_entry::PinnedEntry::new(
        Path::new(socket_path),
        make_bind_dir(socket_path)?,
    )
}

/// The directories a listener was bound through: `<socket_path>.bind-<hex>` and, for a long path, its
/// `senpi-bind-XXXXXX` alias. The kernel knows the socket by its name in there, and on macOS that name is what proves a
/// listener with a full backlog alive. So whoever holds the listener holds this too, and drops it before it calls
/// `process::exit`.
#[derive(Debug, Default)]
pub struct BindScratchGuard {
    pub(crate) paths: Vec<PathBuf>,
}

impl BindScratchGuard {
    pub fn sweep(&mut self) {
        for path in self.paths.drain(..) {
            let _ = std::fs::remove_dir_all(path);
        }
    }
}

impl Drop for BindScratchGuard {
    fn drop(&mut self) {
        self.sweep();
    }
}

/// Binds and publishes a POSIX Unix listener at `socket_path` via an owned private bind directory and
/// `hard_link` (`#5319`), returning the listener, published `SocketFileIdentity`, and `BindScratchGuard`.
#[cfg(unix)]
pub fn listen_owned(
    socket_path: &str,
) -> std::io::Result<(
    tokio::net::UnixListener,
    SocketFileIdentity,
    BindScratchGuard,
)> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
    let bind_dir = make_bind_dir(socket_path)?;
    let mut guard = BindScratchGuard {
        paths: vec![bind_dir.clone()],
    };
    let bound = bind_dir.join(BIND_SCRATCH_SOCKET);
    let direct = bound.to_string_lossy().into_owned();
    let bind_target = if direct.len() <= MAX_SOCKET_PATH_BYTES {
        PathBuf::from(&direct)
    } else {
        let root = alias_root()?;
        let alias_path =
            create_fresh_private_dir(|| root.join(format!("{ALIAS_PREFIX}{}", random_suffix())))?;
        guard.paths.push(alias_path.clone());
        let pid = std::process::id();
        let start_time = crate::host_reservations::read_process_start_time(pid).unwrap_or_default();
        let created_at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as u64);
        let owner_json = serde_json::json!({
            "pid": pid,
            "processStartTime": start_time,
            "createdAt": created_at,
        });
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true).mode(0o600);
        use std::io::Write;
        let mut file = opts.open(alias_path.join(ALIAS_OWNER))?;
        file.write_all(owner_json.to_string().as_bytes())?;
        std::os::unix::fs::symlink(&bind_dir, alias_path.join(ALIAS_LINK))?;
        alias_path.join(ALIAS_LINK).join(BIND_SCRATCH_SOCKET)
    };

    let std_listener = std::os::unix::net::UnixListener::bind(&bind_target)?;
    std_listener.set_nonblocking(true)?;
    std::fs::set_permissions(&bound, std::fs::Permissions::from_mode(0o600))?;
    let entry = std::fs::symlink_metadata(&bound)?;
    let listener = tokio::net::UnixListener::from_std(std_listener)?;
    // Published last: nothing after this can fail and leave the entry behind.
    if let Err(err) = std::fs::hard_link(&bound, socket_path) {
        drop(listener);
        if err.kind() == std::io::ErrorKind::AlreadyExists {
            return Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                format!(
                    "{socket_path}: address already in use (an entry took the endpoint before the bind was published)."
                ),
            ));
        }
        return Err(err);
    }
    let identity = SocketFileIdentity {
        dev: entry.dev(),
        ino: entry.ino(),
    };
    Ok((listener, identity, guard))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_and_formats_unix_socket_addresses() {
        let agent_dir = Path::new("/tmp/agent");
        let default = agent_dir.join("rpc").join("rpc.sock");
        for (value, path) in [
            ("unix://", &*default.to_string_lossy()),
            ("unix:///x", "/x"),
            ("unix://a.sock", "a.sock"),
            ("/x", "/x"),
            ("a.sock", "a.sock"),
            ("./a.sock", "./a.sock"),
        ] {
            assert_eq!(resolve_socket_path(value, agent_dir), path, "{value}");
        }
        let named = if cfg!(target_os = "linux") {
            "\0name"
        } else {
            "@name"
        };
        assert_eq!(resolve_socket_path("unix://@name", agent_dir), named);
        assert_eq!(
            format_socket_address("/var/run/a.sock"),
            "unix:///var/run/a.sock"
        );
        assert_eq!(format_socket_address("\0senpi-abs"), "unix://@senpi-abs");
    }

    #[test]
    fn root_mode_is_guarded_checks_owner_and_sticky_or_private_bits() {
        assert!(root_mode_is_guarded(0o1777, 0, Some(1000)));
        assert!(root_mode_is_guarded(0o700, 1000, Some(1000)));
        assert!(!root_mode_is_guarded(0o777, 1000, Some(1000)));
        assert!(!root_mode_is_guarded(0o700, 2000, Some(1000)));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn listen_owned_publishes_via_hard_link_and_refuses_preexisting_entry() {
        let dir = tempfile::tempdir().expect("tempdir");
        let sock = dir.path().join("rpc.sock");
        let (listener, identity, guard) =
            listen_owned(sock.to_str().expect("utf8")).expect("listen_owned");
        let published = || crate::socket_ownership::stat_socket_identity(&sock).expect("stat");
        assert_eq!(published(), Some(identity));
        // While the listener lives, the name the kernel knows it by is there and is the same socket.
        let scratch = guard.paths.clone();
        let bound = scratch[0].join(BIND_SCRATCH_SOCKET);
        assert_eq!(
            crate::socket_ownership::stat_socket_identity(&bound).expect("stat"),
            Some(identity)
        );

        // Attempting to publish over an occupied path fails with AlreadyExists.
        let err = listen_owned(sock.to_str().expect("utf8")).expect_err("must fail EEXIST");
        assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(published(), Some(identity));
        assert!(bound.exists());
        drop(listener);
        drop(guard);
        assert!(scratch.iter().all(|path| !path.exists()));
        assert_eq!(published(), Some(identity));
    }

    #[cfg(unix)]
    #[test]
    fn a_fresh_private_directory_never_reuses_a_taken_name() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("tempdir");
        let taken = dir.path().join("taken");
        std::fs::create_dir(&taken).expect("mkdir");
        let names = std::cell::RefCell::new(vec![dir.path().join("free"), taken.clone()]);
        let created =
            create_fresh_private_dir(|| names.borrow_mut().pop().expect("name")).expect("free");
        assert_eq!(created, dir.path().join("free"));
        let mode = std::fs::metadata(&created)
            .expect("stat")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o700);
        let error = create_fresh_private_dir(|| taken.clone()).expect_err("only taken names");
        assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
    }
}
