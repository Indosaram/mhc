//! Bounded HTTPS downloads for the external programs mhc installs on demand (comment-checker,
//! ast-grep): a fetcher with connect, idle and total limits, the SHA-256 check of a pinned asset,
//! the `PI_OFFLINE` switch and the executable bit of an installed program.

use sha2::{Digest, Sha256};
use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

pub type FetchFuture = Pin<Box<dyn Future<Output = Result<Vec<u8>, String>> + Send>>;
/// Downloads a URL into memory. Production uses [`http_fetcher`]; tests inject a fake.
pub type Fetcher = Arc<dyn Fn(String) -> FetchFuture + Send + Sync>;

/// Time limits of one download.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    /// Time allowed to open the connection.
    pub connect: Duration,
    /// Longest pause between two reads of the response.
    pub idle: Duration,
    /// Upper bound for the whole download.
    pub total: Duration,
}

/// HTTPS downloads with the process proxy settings and `limits`: a server that stops answering
/// ends the download with an error instead of holding the caller forever. Non-2xx statuses are
/// errors.
pub fn http_fetcher(limits: Limits) -> Fetcher {
    let client = crate::http::client_builder()
        .connect_timeout(limits.connect)
        .read_timeout(limits.idle)
        .timeout(limits.total)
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

/// Lowercase hex SHA-256 of `bytes`.
pub fn hex_digest(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// `Ok` when `bytes` hash to `expected`; else an error naming `asset` and both digests.
///
/// # Errors
/// The digest differs.
pub fn verify_digest(asset: &str, bytes: &[u8], expected: &str) -> Result<(), String> {
    let actual = hex_digest(bytes);
    if actual == expected {
        Ok(())
    } else {
        Err(format!(
            "checksum mismatch for {asset}: expected {expected}, got {actual}"
        ))
    }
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

/// Sets mode 0755 on Unix; nothing elsewhere.
///
/// # Errors
/// The permissions cannot be changed.
pub fn make_executable(path: &Path) -> std::io::Result<()> {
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
        let fetch = http_fetcher(Limits {
            connect: Duration::from_secs(2),
            idle: Duration::from_millis(200),
            total: Duration::from_millis(500),
        });
        let outcome = tokio::time::timeout(
            Duration::from_secs(20),
            fetch(format!("http://{address}/asset")),
        )
        .await
        .expect("a stalled download must end without the caller's own deadline");
        assert!(outcome.is_err(), "{outcome:?}");
        holder.abort();
    }

    #[test]
    fn a_digest_mismatch_names_both_digests() {
        let expected = hex_digest(b"pinned");
        assert_eq!(verify_digest("a.zip", b"pinned", &expected), Ok(()));
        let error = verify_digest("a.zip", b"other", &expected).expect_err("mismatch");
        assert!(error.contains(&expected) && error.contains(&hex_digest(b"other")));
    }
}
