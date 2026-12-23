//! The few values the tool child imports from senpi `../socket-transport.ts` and `../socket-ownership.ts`,
//! copied from maho-rpc (`socket_transport.rs`, `socket_ownership.rs`) so this crate does not depend on it.
//! The secret file itself is written only here: maho-rpc re-exports these functions.
//! Only `MAX_SOCKET_PATH_BYTES` is taken from socket-ownership.

/// `MAX_SOCKET_PATH_BYTES` (socket-ownership.ts).
pub const MAX_SOCKET_PATH_BYTES: usize = 103;

use std::{
    io::{self, Write},
    path::{Path, PathBuf},
};
use subtle::ConstantTimeEq;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
pub const SOCKET_SECRET_BYTES: usize = 32;
pub const SOCKET_SECRET_SUFFIX: &str = ".secret";
pub const SOCKET_SECRET_FILE_ENV: &str = "SENPI_RPC_SOCKET_SECRET_FILE";
pub const SOCKET_HANDSHAKE_TIMEOUT_MS: u64 = 2000;
pub const WINDOWS_PIPE_PREFIX: &str = "\\\\.\\pipe\\senpi-rpc-";
/// `path.win32.normalize` for the forms this transport accepts: separators unified, `.`/`..`
/// resolved, and a drive or UNC prefix preserved.
fn normalize_win32(path: &str) -> String {
    let path = path.replace('/', "\\");
    let (prefix, rest) = if path.len() >= 2 && path.as_bytes()[1] == b':' {
        (path[..2].to_owned(), path[2..].to_owned())
    } else if path.starts_with("\\\\") {
        let trimmed = path.trim_start_matches('\\');
        let mut parts = trimmed.splitn(3, '\\');
        let server = parts.next().unwrap_or_default();
        let share = parts.next().unwrap_or_default();
        (
            format!("\\\\{server}\\{share}"),
            format!("\\{}", parts.next().unwrap_or_default()),
        )
    } else {
        (String::new(), path.clone())
    };
    let mut segments: Vec<&str> = Vec::new();
    for segment in rest.split('\\') {
        match segment {
            "" | "." => {}
            ".." => {
                segments.pop();
            }
            other => segments.push(other),
        }
    }
    let joined = segments.join("\\");
    if prefix.is_empty() {
        joined
    } else if joined.is_empty() {
        format!("{prefix}\\")
    } else {
        format!("{prefix}\\{joined}")
    }
}
/// The transport address a logical socket path resolves to: the path itself off Windows, a
/// secret-derived named pipe on Windows. Mirrors senpi's `resolveSocketTransportAddress`.
pub fn resolve_socket_transport_address(
    socket_path: &str,
    platform: &str,
    secret: Option<&[u8]>,
) -> Result<String, String> {
    if platform != "win32" {
        return Ok(socket_path.into());
    }
    if socket_path.to_lowercase().starts_with("\\\\.\\pipe\\") {
        return Ok(socket_path.into());
    }
    let bytes = socket_path.as_bytes();
    let drive_qualified = bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/');
    let unc = socket_path.starts_with("\\\\") && !socket_path.starts_with("\\\\/");
    if !drive_qualified && !unc {
        return Err(format!(
            "Windows RPC socket path must be drive-qualified or UNC: {socket_path}"
        ));
    }
    let mut identity = normalize_win32(socket_path).to_lowercase().into_bytes();
    if let Some(secret) = secret {
        identity.extend_from_slice(secret);
    }
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(&identity)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    Ok(format!(
        "{WINDOWS_PIPE_PREFIX}{}",
        digest.get(..32).unwrap_or(&digest)
    ))
}
pub fn socket_secret_path(logical_path: &str) -> Result<String, String> {
    if logical_path.to_lowercase().starts_with("\\\\.\\pipe\\") {
        return Err(format!(
            "Windows RPC named-pipe addresses need a logical filesystem path for their secret: {logical_path}"
        ));
    }
    Ok(format!("{logical_path}{SOCKET_SECRET_SUFFIX}"))
}
pub fn read_socket_secret(path: &Path) -> io::Result<[u8; SOCKET_SECRET_BYTES]> {
    std::fs::read(path)?.try_into().map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid RPC socket secret: {}", path.display()),
        )
    })
}
/// A fresh secret in an owner-only file beside `path`, to be moved to `path`.
fn stage_socket_secret(path: &Path) -> io::Result<(PathBuf, [u8; SOCKET_SECRET_BYTES])> {
    let mut secret = [0; SOCKET_SECRET_BYTES];
    getrandom::fill(&mut secret).map_err(|error| io::Error::other(error.to_string()))?;
    let staging = maho_support::unique_temp_path(path);
    let mut file = crate::owner_only::create_owner_only_file(&staging)?;
    let written = file.write_all(&secret).and_then(|()| file.sync_all());
    drop(file);
    if let Err(error) = written {
        let _ = std::fs::remove_file(&staging);
        return Err(error);
    }
    Ok((staging, secret))
}
/// Moves a staged secret into place and makes the new name durable.
fn finish_socket_secret(
    path: &Path,
    staging: &Path,
    publish: fn(&Path, &Path) -> io::Result<()>,
) -> io::Result<()> {
    if let Err(error) = publish(staging, path) {
        let _ = std::fs::remove_file(staging);
        return Err(error);
    }
    #[cfg(unix)]
    if let Ok(dir) = std::fs::File::open(path.parent().unwrap_or_else(|| Path::new("."))) {
        let _ = dir.sync_all();
    }
    Ok(())
}
/// An existing valid secret. On Windows one from a version that left it with the folder's permissions
/// is restricted to its owner.
fn read_own_socket_secret(path: &Path) -> io::Result<[u8; SOCKET_SECRET_BYTES]> {
    let secret = read_socket_secret(path)?;
    #[cfg(windows)]
    crate::owner_only::restrict_to_owner(path)?;
    Ok(secret)
}
/// Creates (without replacing an existing valid secret) a 32-byte RPC socket secret (senpi#4199).
/// Concurrent creators all return the secret of the one that published first.
pub fn create_socket_secret(path: &Path) -> io::Result<[u8; SOCKET_SECRET_BYTES]> {
    if let Some(parent) = path.parent() {
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(parent)?;
    }
    if read_socket_secret(path).is_ok() {
        return read_own_socket_secret(path);
    }
    let (staging, secret) = stage_socket_secret(path)?;
    match finish_socket_secret(path, &staging, crate::owner_only::publish_new) {
        Ok(()) => Ok(secret),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => read_socket_secret(path)
            .map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "RPC socket secret is invalid and was not replaced: {}",
                        path.display()
                    ),
                )
            }),
        Err(error) => Err(error),
    }
}
pub fn ensure_socket_secret(path: &Path) -> io::Result<[u8; SOCKET_SECRET_BYTES]> {
    match read_own_socket_secret(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => create_socket_secret(path),
        Err(error) if error.kind() == io::ErrorKind::InvalidData => {
            let (staging, secret) = stage_socket_secret(path)?;
            finish_socket_secret(path, &staging, maho_support::rename_over)?;
            Ok(secret)
        }
        result => result,
    }
}
pub async fn authenticate_socket(
    socket: &mut (impl AsyncRead + Unpin),
    secret: &[u8],
) -> io::Result<()> {
    let mut received = vec![0; secret.len()];
    tokio::time::timeout(
        std::time::Duration::from_millis(SOCKET_HANDSHAKE_TIMEOUT_MS),
        socket.read_exact(&mut received),
    )
    .await
    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "RPC socket handshake timed out"))??;
    if bool::from(received.ct_eq(secret)) {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "RPC socket authentication failed",
        ))
    }
}
pub async fn send_socket_handshake(
    socket: &mut (impl AsyncWrite + Unpin),
    secret: &[u8],
) -> io::Result<()> {
    socket.write_all(secret).await
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn transport_address_passes_through_off_windows_and_validates_win32_paths() {
        assert_eq!(
            resolve_socket_transport_address("/tmp/rpc.sock", "linux", None).unwrap(),
            "/tmp/rpc.sock"
        );
        assert_eq!(
            resolve_socket_transport_address("\\\\.\\pipe\\senpi-rpc-abc", "win32", None).unwrap(),
            "\\\\.\\pipe\\senpi-rpc-abc"
        );
        assert!(resolve_socket_transport_address("relative\\socket", "win32", None).is_err());
        let name =
            resolve_socket_transport_address("C:/Agent Dir/rpc.sock", "win32", Some(&[7; 32]))
                .unwrap();
        assert!(name.starts_with(WINDOWS_PIPE_PREFIX));
        assert_eq!(name.len(), WINDOWS_PIPE_PREFIX.len() + 32);
        let same = resolve_socket_transport_address(
            "C:\\Agent Dir\\.\\..\\Agent Dir\\rpc.sock",
            "win32",
            Some(&[7; 32]),
        )
        .unwrap();
        assert_eq!(name, same);
        assert_ne!(
            name,
            resolve_socket_transport_address("C:/Agent Dir/rpc.sock", "win32", Some(&[8; 32]))
                .unwrap()
        );
    }
    #[test]
    fn existing_secret_is_reused_and_bad_length_replaced() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("rpc.secret");
        let secret = ensure_socket_secret(&path).unwrap();
        assert_eq!(ensure_socket_secret(&path).unwrap(), secret);
        std::fs::write(&path, [0]).unwrap();
        assert_eq!(ensure_socket_secret(&path).unwrap().len(), 32);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }
    #[test]
    fn a_second_creator_returns_the_published_secret() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("rpc.secret");
        let secret = create_socket_secret(&path).unwrap();
        assert_eq!(create_socket_secret(&path).unwrap(), secret);
        assert_eq!(read_socket_secret(&path).unwrap(), secret);
        std::fs::write(&path, [0]).unwrap();
        assert_eq!(
            create_socket_secret(&path).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(std::fs::read(&path).unwrap(), [0]);
        // No staged file is left behind.
        assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 1);
    }
    #[cfg(windows)]
    #[test]
    fn a_secret_is_only_for_the_current_user() {
        use crate::owner_only::dacl_summary;
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("rpc.secret");
        create_socket_secret(&path).unwrap();
        assert_eq!(dacl_summary(&path), (1, true));
        // A secret from an older version has the permissions of its folder.
        std::fs::write(&path, [0]).unwrap();
        ensure_socket_secret(&path).unwrap();
        assert_eq!(dacl_summary(&path), (1, true));
        let old = temp.path().join("old.secret");
        std::fs::write(&old, [7; SOCKET_SECRET_BYTES]).unwrap();
        assert_ne!(dacl_summary(&old), (1, true));
        assert_eq!(
            ensure_socket_secret(&old).unwrap(),
            [7; SOCKET_SECRET_BYTES]
        );
        assert_eq!(dacl_summary(&old), (1, true));
    }
    #[tokio::test]
    async fn handshake_leaves_protocol_bytes_unconsumed() {
        let (mut client, mut server) = tokio::io::duplex(64);
        let secret = [7; 32];
        send_socket_handshake(&mut client, &secret).await.unwrap();
        client.write_all(b"{}\n").await.unwrap();
        authenticate_socket(&mut server, &secret).await.unwrap();
        let mut line = [0; 3];
        server.read_exact(&mut line).await.unwrap();
        assert_eq!(&line, b"{}\n");
    }
    #[tokio::test]
    async fn wrong_secret_is_rejected() {
        let (mut client, mut server) = tokio::io::duplex(64);
        send_socket_handshake(&mut client, &[1; 32]).await.unwrap();
        assert_eq!(
            authenticate_socket(&mut server, &[2; 32])
                .await
                .unwrap_err()
                .kind(),
            io::ErrorKind::PermissionDenied
        );
    }
}
