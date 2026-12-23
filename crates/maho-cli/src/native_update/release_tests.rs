use super::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

fn own_asset(target: &str) -> String {
    asset_name_for_target(target).expect("own asset name")
}

#[test]
fn offline_flags_require_an_explicit_truthy_value() {
    for value in [None, Some(""), Some("0"), Some("false"), Some("no")] {
        assert!(!is_env_truthy(value));
    }
    for value in ["1", "true", "TRUE", "yes", "YeS"] {
        assert!(is_env_truthy(Some(value)));
    }
}

#[test]
fn prerelease_identifiers_compare_numerically_and_ignore_build_metadata() {
    assert_eq!(
        compare_versions("1.0.0-alpha.10", "1.0.0-alpha.2"),
        Ok(Ordering::Greater)
    );
    assert_eq!(
        compare_versions("2026.10.20-dev.10", "2026.10.20-dev.2"),
        Ok(Ordering::Greater)
    );
    assert_eq!(
        compare_versions("1.0.0+build.1", "1.0.0+build.2"),
        Ok(Ordering::Equal)
    );
}

#[test]
fn current_version_returns_non_empty_identity() {
    let version = current_version();
    assert!(!version.trim().is_empty());
}

#[test]
fn target_mapping_covers_known_platforms_and_rejects_unknown() {
    assert_eq!(target_from_str("linux-x86_64"), Ok("linux-x86_64"));
    assert_eq!(target_from_str("macos-aarch64"), Ok("macos-aarch64"));
    assert_eq!(target_from_str("linux-aarch64"), Ok("linux-aarch64"));
    assert_eq!(target_from_str("macos-x86_64"), Ok("macos-x86_64"));
    assert_eq!(target_from_str("windows-x86_64"), Ok("windows-x86_64"));
    assert!(target_from_str("linux-armv7").is_err());
    assert!(target_from_str("unknown-x86_64").is_err());
    assert!(target_from_str("").is_err());
}

#[test]
fn asset_names_map_to_expected_package_archives() {
    assert_eq!(
        asset_name_for_target("linux-x86_64"),
        Ok("mhc-linux-x86_64.tar.gz".to_string())
    );
    assert_eq!(
        asset_name_for_target("macos-aarch64"),
        Ok("mhc-macos-aarch64.tar.gz".to_string())
    );
    assert_eq!(
        asset_name_for_target("linux-aarch64"),
        Ok("mhc-linux-aarch64.tar.gz".to_string())
    );
    assert_eq!(
        asset_name_for_target("macos-x86_64"),
        Ok("mhc-macos-x86_64.tar.gz".to_string())
    );
    assert_eq!(
        asset_name_for_target("windows-x86_64"),
        Ok("mhc-windows-x86_64.zip".to_string())
    );
    assert!(asset_name_for_target("freebsd-x86_64").is_err());
}

#[test]
fn compare_versions_calver_3_part_and_4_part() {
    assert_eq!(
        compare_versions("2026.10.20", "2026.10.19"),
        Ok(Ordering::Greater)
    );
    assert_eq!(
        compare_versions("2026.10.19", "2026.10.20"),
        Ok(Ordering::Less)
    );
    assert_eq!(
        compare_versions("2026.10.20", "2026.10.20"),
        Ok(Ordering::Equal)
    );

    assert_eq!(
        compare_versions("2026.10.19.2", "2026.10.19.1"),
        Ok(Ordering::Greater)
    );
    assert_eq!(
        compare_versions("2026.10.19.1", "2026.10.19.2"),
        Ok(Ordering::Less)
    );
    assert_eq!(
        compare_versions("2026.10.19.2", "2026.10.19.2"),
        Ok(Ordering::Equal)
    );

    assert_eq!(
        compare_versions("2026.10.19.2", "2026.10.19"),
        Ok(Ordering::Greater)
    );
    assert_eq!(
        compare_versions("2026.10.19", "2026.10.19.2"),
        Ok(Ordering::Less)
    );

    assert_eq!(
        compare_versions("2026.10.20", "2026.10.19.99"),
        Ok(Ordering::Greater)
    );
}

#[test]
fn compare_versions_dev_dash_revisions_and_dates() {
    assert_eq!(
        compare_versions("2026.10.20-1", "2026.10.20"),
        Ok(Ordering::Greater)
    );
    assert_eq!(
        compare_versions("2026.10.20-2", "2026.10.20-1"),
        Ok(Ordering::Greater)
    );
    assert_eq!(
        compare_versions("2026.10.20-1", "2026.10.20-2"),
        Ok(Ordering::Less)
    );

    assert_eq!(
        compare_versions("2026.10.20.1", "2026.10.20-1"),
        Ok(Ordering::Equal)
    );
    assert_eq!(
        compare_versions("2026.10.21", "2026.10.20-2"),
        Ok(Ordering::Greater)
    );
}

#[test]
fn compare_versions_optional_v_and_leading_zeros() {
    assert_eq!(
        compare_versions("v2026.10.20", "2026.10.20"),
        Ok(Ordering::Equal)
    );
    assert_eq!(
        compare_versions("V2026.10.20", "v2026.10.20"),
        Ok(Ordering::Equal)
    );
    assert_eq!(
        compare_versions("v2026.10.19.2", "2026.10.19.1"),
        Ok(Ordering::Greater)
    );
    assert_eq!(
        compare_versions("2026.04.05", "2026.4.5"),
        Ok(Ordering::Equal)
    );
    assert_eq!(
        compare_versions("2026.10.01", "2026.09.30"),
        Ok(Ordering::Greater)
    );
}

#[test]
fn compare_versions_semver_and_workspace_baseline() {
    assert_eq!(compare_versions("1.2.3", "1.2.2"), Ok(Ordering::Greater));
    assert_eq!(compare_versions("1.2.3", "1.2.3"), Ok(Ordering::Equal));
    assert_eq!(compare_versions("1.2.2", "1.2.3"), Ok(Ordering::Less));

    assert_eq!(
        compare_versions("2026.10.20", "0.0.0"),
        Ok(Ordering::Greater)
    );
    assert_eq!(compare_versions("0.0.0", "2026.10.20"), Ok(Ordering::Less));
}

#[test]
fn compare_versions_prerelease_rules() {
    assert_eq!(
        compare_versions("2026.10.20", "2026.10.20-dev"),
        Ok(Ordering::Greater)
    );
    assert_eq!(
        compare_versions("2026.10.20-dev", "2026.10.20"),
        Ok(Ordering::Less)
    );

    assert_eq!(
        compare_versions("2026.10.20-dev.2", "2026.10.20-dev.1"),
        Ok(Ordering::Greater)
    );
    assert_eq!(
        compare_versions("2026.10.20-dev.1", "2026.10.20-dev.2"),
        Ok(Ordering::Less)
    );

    assert_eq!(
        compare_versions("2026.10.20.1", "2026.10.20.1-dev"),
        Ok(Ordering::Greater)
    );
    assert_eq!(
        compare_versions("1.0.0", "1.0.0-alpha.1"),
        Ok(Ordering::Greater)
    );
}

#[test]
fn compare_versions_rejects_invalid_inputs() {
    assert!(compare_versions("invalid", "2026.10.20").is_err());
    assert!(compare_versions("2026.10.20", "invalid").is_err());
    assert!(compare_versions("", "2026.10.20").is_err());
    assert!(compare_versions("v", "2026.10.20").is_err());
    assert!(compare_versions("2026.xx.yy", "2026.10.20").is_err());
    for invalid in [
        "2026.00.10",
        "2026.13.01",
        "2026.02.29",
        "2026.04.31",
        "2026.10.20.18446744073709551616",
    ] {
        assert!(
            compare_versions(invalid, "2026.10.20").is_err(),
            "{invalid}"
        );
    }
    assert_eq!(
        compare_versions("2028.02.29", "2028.02.28"),
        Ok(Ordering::Greater)
    );
}

#[test]
fn is_newer_version_evaluates_correctly() {
    assert_eq!(is_newer_version("2026.10.20", "2026.10.19"), Ok(true));
    assert_eq!(is_newer_version("2026.10.19", "2026.10.20"), Ok(false));
    assert_eq!(is_newer_version("2026.10.20", "2026.10.20"), Ok(false));
}

#[test]
fn release_versions_parse_and_local_labels_do_not() {
    assert!(parse_version(current_version()).is_ok());
    assert!(parse_version("2026.11.08").is_ok());
    assert!(parse_version("dev-owner").is_err());
}

#[test]
fn local_labels_resolve_to_the_version_directory_they_run_from() {
    // A payload built with `MHC_BUILD_VERSION=dev-owner` and dropped into versions/<v>/
    // reports that label; the update must compare against <v>, not die parsing the label.
    assert_eq!(
        resolve_installed_version("dev-owner", Some("2026.11.08")),
        Ok("2026.11.08".to_owned())
    );
    assert_eq!(
        resolve_installed_version("dev-owner", Some("v2026.11.08")),
        Ok("v2026.11.08".to_owned())
    );
    assert_eq!(
        resolve_installed_version("dev-owner", None),
        Err("this mhc build reports version 'dev-owner', which is not a release version, so it cannot update itself; reinstall using the release installer".to_owned())
    );
    assert!(resolve_installed_version("dev-owner", Some("not-a-version")).is_err());
}

#[test]
fn release_stamps_win_over_the_version_directory() {
    assert_eq!(
        resolve_installed_version("2026.11.08", Some("2026.11.01")),
        Ok("2026.11.08".to_owned())
    );
    assert_eq!(
        resolve_installed_version(" 2026.11.08 ", None),
        Ok("2026.11.08".to_owned())
    );
}

async fn start_mock_release_server(
    payload: String,
    status: &'static str,
) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind listener");
    let addr = listener.local_addr().expect("local addr");
    let url = format!("http://127.0.0.1:{}/releases/latest", addr.port());
    let handle = tokio::spawn(async move {
        if let Ok((mut socket, _)) = listener.accept().await {
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                let mut byte = [0];
                socket.read_exact(&mut byte).await.expect("request headers");
                request.push(byte[0]);
            }
            let response = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                payload.len()
            );
            let _ = socket.write_all(response.as_bytes()).await;
        }
    });
    (url, handle)
}

#[tokio::test]
async fn latest_resolves_valid_release_and_assets() {
    let asset = own_asset("linux-x86_64");
    let checksum = format!("{asset}.sha256");
    let release_json = serde_json::json!({
        "tag_name": "v2026.10.20.1",
        "draft": false,
        "prerelease": false,
        "assets": [
            {
                "name": asset,
                "browser_download_url": format!("http://127.0.0.1:8999/download/{asset}")
            },
            {
                "name": checksum,
                "browser_download_url": format!("http://127.0.0.1:8999/download/{checksum}")
            }
        ]
    })
    .to_string();

    let (url, server) = start_mock_release_server(release_json, "200 OK").await;
    let release = latest_from_endpoint(Some(&url), Some("linux-x86_64"))
        .await
        .expect("successful release lookup");
    server.await.expect("server join");

    assert_eq!(release.version, "2026.10.20.1");
    assert_eq!(release.tag, "v2026.10.20.1");
    assert_eq!(release.asset_name, asset);
    assert_eq!(
        release.asset_url,
        format!("http://127.0.0.1:8999/download/{asset}")
    );
    assert_eq!(
        release.checksum_url,
        format!("http://127.0.0.1:8999/download/{checksum}")
    );
}

#[tokio::test]
async fn latest_rejects_draft_release() {
    let release_json = serde_json::json!({
        "tag_name": "v2026.10.20.1",
        "draft": true,
        "prerelease": false,
        "assets": [
            {
                "name": "mhc-linux-x86_64.tar.gz",
                "browser_download_url": "http://127.0.0.1:8999/download/mhc-linux-x86_64.tar.gz"
            },
            {
                "name": "mhc-linux-x86_64.tar.gz.sha256",
                "browser_download_url": "http://127.0.0.1:8999/download/mhc-linux-x86_64.tar.gz.sha256"
            }
        ]
    }).to_string();

    let (url, server) = start_mock_release_server(release_json, "200 OK").await;
    let result = latest_from_endpoint(Some(&url), Some("linux-x86_64")).await;
    server.await.expect("server join");

    assert!(result.is_err());
    assert!(result.unwrap_err().contains("draft"));
}

#[tokio::test]
async fn latest_rejects_prerelease() {
    let release_json = serde_json::json!({
        "tag_name": "v2026.10.20.1",
        "draft": false,
        "prerelease": true,
        "assets": [
            {
                "name": "mhc-linux-x86_64.tar.gz",
                "browser_download_url": "http://127.0.0.1:8999/download/mhc-linux-x86_64.tar.gz"
            },
            {
                "name": "mhc-linux-x86_64.tar.gz.sha256",
                "browser_download_url": "http://127.0.0.1:8999/download/mhc-linux-x86_64.tar.gz.sha256"
            }
        ]
    }).to_string();

    let (url, server) = start_mock_release_server(release_json, "200 OK").await;
    let result = latest_from_endpoint(Some(&url), Some("linux-x86_64")).await;
    server.await.expect("server join");

    assert!(result.is_err());
    assert!(result.unwrap_err().contains("prerelease"));
}

#[tokio::test]
async fn latest_rejects_missing_target_asset() {
    let release_json = serde_json::json!({
        "tag_name": "v2026.10.20.1",
        "draft": false,
        "prerelease": false,
        "assets": [
            {
                "name": "mhc-macos-aarch64.tar.gz",
                "browser_download_url": "http://127.0.0.1:8999/download/mhc-macos-aarch64.tar.gz"
            },
            {
                "name": "mhc-macos-aarch64.tar.gz.sha256",
                "browser_download_url": "http://127.0.0.1:8999/download/mhc-macos-aarch64.tar.gz.sha256"
            }
        ]
    }).to_string();

    let (url, server) = start_mock_release_server(release_json, "200 OK").await;
    let result = latest_from_endpoint(Some(&url), Some("linux-x86_64")).await;
    server.await.expect("server join");

    assert!(result.is_err());
    assert!(result.unwrap_err().contains("missing asset for target"));
}

#[tokio::test]
async fn latest_rejects_missing_checksum_asset() {
    let asset = own_asset("linux-x86_64");
    let release_json = serde_json::json!({
        "tag_name": "v2026.10.20.1",
        "draft": false,
        "prerelease": false,
        "assets": [
            {
                "name": asset,
                "browser_download_url": format!("http://127.0.0.1:8999/download/{asset}")
            }
        ]
    })
    .to_string();

    let (url, server) = start_mock_release_server(release_json, "200 OK").await;
    let result = latest_from_endpoint(Some(&url), Some("linux-x86_64")).await;
    server.await.expect("server join");

    assert!(result.is_err());
    assert!(result.unwrap_err().contains("missing checksum asset"));
}

#[tokio::test]
async fn latest_rejects_invalid_tag_name() {
    let release_json = serde_json::json!({
        "tag_name": "not-a-valid-tag",
        "draft": false,
        "prerelease": false,
        "assets": [
            {
                "name": "mhc-linux-x86_64.tar.gz",
                "browser_download_url": "http://127.0.0.1:8999/download/mhc-linux-x86_64.tar.gz"
            },
            {
                "name": "mhc-linux-x86_64.tar.gz.sha256",
                "browser_download_url": "http://127.0.0.1:8999/download/mhc-linux-x86_64.tar.gz.sha256"
            }
        ]
    }).to_string();

    let (url, server) = start_mock_release_server(release_json, "200 OK").await;
    let result = latest_from_endpoint(Some(&url), Some("linux-x86_64")).await;
    server.await.expect("server join");

    assert!(result.is_err());
    assert!(result.unwrap_err().contains("invalid tag"));
}

#[tokio::test]
async fn latest_rejects_non_loopback_http_endpoint() {
    let result = latest_from_endpoint(
        Some("http://example.com/releases/latest"),
        Some("linux-x86_64"),
    )
    .await;
    assert!(result.is_err());
    assert!(
        result
            .unwrap_err()
            .contains("HTTP is only permitted for loopback")
    );
}

#[tokio::test]
async fn latest_rejects_non_loopback_asset_url_from_loopback_endpoint() {
    let asset = own_asset("linux-x86_64");
    let checksum = format!("{asset}.sha256");
    let release_json = serde_json::json!({
        "tag_name": "v2026.10.20.1",
        "draft": false,
        "prerelease": false,
        "assets": [
            {
                "name": asset,
                "browser_download_url": format!("http://evil.com/{asset}")
            },
            {
                "name": checksum,
                "browser_download_url": format!("http://127.0.0.1:8999/download/{checksum}")
            }
        ]
    })
    .to_string();

    let (url, server) = start_mock_release_server(release_json, "200 OK").await;
    let result = latest_from_endpoint(Some(&url), Some("linux-x86_64")).await;
    server.await.expect("server join");

    assert!(result.is_err());
    assert!(result.unwrap_err().contains("non-loopback asset URL"));
}

#[tokio::test]
async fn latest_rejects_http_server_error() {
    let (url, server) =
        start_mock_release_server("{}".to_string(), "500 Internal Server Error").await;
    let result = latest_from_endpoint(Some(&url), Some("linux-x86_64")).await;
    server.await.expect("server join");

    assert!(result.is_err());
    assert!(result.unwrap_err().contains("HTTP status 500"));
}

#[tokio::test]
async fn available_cached_returns_release_when_cached_version_is_newer() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let cache_file = temp_dir.path().join("cache/mhc-latest-release.json");
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();

    let record = CacheRecord {
        schema_version: 1,
        endpoint: "https://api.github.com/repos/Indosaram/mhc/releases/latest".to_string(),
        target: "linux-x86_64".to_string(),
        checked_at: now,
        success: true,
        release: Some(Release {
            version: "9999.12.31".to_string(),
            tag: "v9999.12.31".to_string(),
            asset_url: "https://github.com/Indosaram/mhc/releases/download/v9999.12.31/mhc-linux-x86_64.tar.gz".to_string(),
            checksum_url: "https://github.com/Indosaram/mhc/releases/download/v9999.12.31/mhc-linux-x86_64.tar.gz.sha256".to_string(),
            signature_url: None,
            asset_name: "mhc-linux-x86_64.tar.gz".to_string(),
        }),
        failure_reason: None,
    };
    write_cache_atomic(&cache_file, &record).expect("write cache");

    let cached = available_cached_with(
        &cache_file,
        Some("https://api.github.com/repos/Indosaram/mhc/releases/latest"),
        Some("linux-x86_64"),
        Some(true),
        false,
    )
    .await;

    assert!(cached.is_some());
    assert_eq!(cached.unwrap().version, "9999.12.31");
}

#[tokio::test]
async fn available_cached_returns_none_when_cached_version_is_older_or_equal() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let cache_file = temp_dir.path().join("cache/mhc-latest-release.json");
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();

    let record = CacheRecord {
        schema_version: 1,
        endpoint: "https://api.github.com/repos/Indosaram/mhc/releases/latest".to_string(),
        target: "linux-x86_64".to_string(),
        checked_at: now,
        success: true,
        release: Some(Release {
            version: "0.0.0".to_string(),
            tag: "v0.0.0".to_string(),
            asset_url: "https://github.com/Indosaram/mhc/releases/download/v0.0.0/mhc-linux-x86_64.tar.gz".to_string(),
            checksum_url: "https://github.com/Indosaram/mhc/releases/download/v0.0.0/mhc-linux-x86_64.tar.gz.sha256".to_string(),
            signature_url: None,
            asset_name: "mhc-linux-x86_64.tar.gz".to_string(),
        }),
        failure_reason: None,
    };
    write_cache_atomic(&cache_file, &record).expect("write cache");

    let cached = available_cached_with(
        &cache_file,
        Some("https://api.github.com/repos/Indosaram/mhc/releases/latest"),
        Some("linux-x86_64"),
        Some(true),
        false,
    )
    .await;

    assert!(cached.is_none());
}

#[tokio::test]
async fn available_cached_avoids_storms_on_recent_cached_failure() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let cache_file = temp_dir.path().join("cache/mhc-latest-release.json");
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();

    let record = CacheRecord {
        schema_version: 1,
        endpoint: "https://api.github.com/repos/Indosaram/mhc/releases/latest".to_string(),
        target: "linux-x86_64".to_string(),
        checked_at: now,
        success: false,
        release: None,
        failure_reason: Some("HTTP 500".to_string()),
    };
    write_cache_atomic(&cache_file, &record).expect("write cache");

    let cached = available_cached_with(
        &cache_file,
        Some("https://api.github.com/repos/Indosaram/mhc/releases/latest"),
        Some("linux-x86_64"),
        Some(false),
        false,
    )
    .await;

    assert!(cached.is_none());
}

#[tokio::test]
async fn available_cached_handles_malformed_cache_without_panic() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let cache_file = temp_dir.path().join("cache/mhc-latest-release.json");
    std::fs::create_dir_all(cache_file.parent().unwrap()).unwrap();
    std::fs::write(&cache_file, b"corrupted non-json bytes \x00\xff").unwrap();

    let cached = available_cached_with(
        &cache_file,
        Some("https://api.github.com/repos/Indosaram/mhc/releases/latest"),
        Some("linux-x86_64"),
        Some(true),
        false,
    )
    .await;

    assert!(cached.is_none());
}

#[test]
fn cache_replacement_updates_existing_file_without_leaving_temporary_files() {
    let directory = tempfile::tempdir().expect("cache directory");
    let path = directory.path().join("release.json");
    let mut record = CacheRecord {
        schema_version: CACHE_SCHEMA_VERSION,
        endpoint: "http://127.0.0.1/releases/latest".into(),
        target: "linux-x86_64".into(),
        checked_at: 1,
        success: false,
        release: None,
        failure_reason: Some("first failure".into()),
    };
    write_cache_atomic(&path, &record).expect("initial cache");
    record.checked_at = 2;
    record.failure_reason = Some("second failure".into());
    write_cache_atomic(&path, &record).expect("replace cache");
    let stored: CacheRecord =
        serde_json::from_slice(&std::fs::read(&path).expect("cache bytes")).expect("cache record");
    assert_eq!(stored.checked_at, 2);
    assert_eq!(stored.failure_reason.as_deref(), Some("second failure"));
    assert_eq!(
        std::fs::read_dir(directory.path())
            .expect("cache entries")
            .count(),
        1
    );
}

#[tokio::test]
async fn offline_cache_read_requires_no_release_server() {
    let root = tempfile::tempdir().expect("cache directory");
    let path = root.path().join("mhc-latest-release.json");
    let record = CacheRecord {
        schema_version: CACHE_SCHEMA_VERSION,
        endpoint: "http://127.0.0.1:1/releases/latest".into(),
        target: "linux-x86_64".into(),
        checked_at: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_secs(),
        success: true,
        release: Some(Release {
            version: "9999.12.31".into(),
            tag: "v9999.12.31".into(),
            asset_name: "mhc-linux-x86_64.tar.gz".into(),
            asset_url: "http://127.0.0.1:1/package".into(),
            checksum_url: "http://127.0.0.1:1/checksum".into(),
            signature_url: None,
        }),
        failure_reason: None,
    };
    write_cache_atomic(&path, &record).expect("cache publication");
    let cached = available_cached_with(
        &path,
        Some(&record.endpoint),
        Some(&record.target),
        Some(true),
        false,
    )
    .await;
    assert_eq!(
        cached.map(|release| release.version),
        Some("9999.12.31".into())
    );
}

#[tokio::test]
async fn a_recheck_finds_a_release_published_after_the_cached_answer() {
    let root = tempfile::tempdir().expect("cache directory");
    let path = root.path().join("mhc-latest-release.json");
    let asset = own_asset("linux-x86_64");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let base = format!("http://{}", listener.local_addr().expect("address"));
    let body = serde_json::json!({
        "tag_name": "v9999.12.31",
        "draft": false,
        "prerelease": false,
        "assets": [
            {"name": asset, "browser_download_url": format!("{base}/{asset}")},
            {"name": format!("{asset}.sha256"), "browser_download_url": format!("{base}/{asset}.sha256")},
        ],
    })
    .to_string();
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept");
        let _ = socket.read(&mut [0u8; 2048]).await.expect("request");
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        socket
            .write_all(response.as_bytes())
            .await
            .expect("response");
    });
    let endpoint = format!("{base}/releases/latest");
    let record = CacheRecord {
        schema_version: CACHE_SCHEMA_VERSION,
        endpoint: endpoint.clone(),
        target: "linux-x86_64".into(),
        checked_at: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_secs(),
        success: true,
        release: Some(Release {
            version: "0.0.0".into(),
            tag: "v0.0.0".into(),
            asset_name: asset.clone(),
            asset_url: format!("{base}/{asset}"),
            checksum_url: format!("{base}/{asset}.sha256"),
            signature_url: None,
        }),
        failure_reason: None,
    };
    write_cache_atomic(&path, &record).expect("cache publication");
    let check = async |recheck| {
        available_cached_with(
            &path,
            Some(&endpoint),
            Some("linux-x86_64"),
            Some(false),
            recheck,
        )
        .await
        .map(|release| release.version)
    };
    assert_eq!(check(false).await, None);
    assert_eq!(check(true).await, Some("9999.12.31".into()));
    server.await.expect("server join");
    // The new answer is cached for the sessions that are already running.
    assert_eq!(check(false).await, Some("9999.12.31".into()));
}

#[test]
fn a_failed_step_waits_longer_after_each_failure() {
    const HOUR: u64 = 60 * 60;
    let root = tempfile::tempdir().expect("cache directory");
    let log = FailureLog::at(root.path().join("cache/failure.json"));
    let mut now = 1_000_000;
    assert_eq!(log.recent("v1", now), None);
    for (attempt, hours) in [1, 4, 24, 24].into_iter().enumerate() {
        let error = format!("failure {attempt}");
        log.record("v1", &error, now).expect("record");
        assert_eq!(log.recent("v1", now), Some(error.clone()));
        assert_eq!(log.recent("v1", now + hours * HOUR - 1), Some(error));
        assert_eq!(log.recent("v1", now + hours * HOUR), None);
        assert_eq!(log.recent("v2", now), None, "another release is tried");
        assert_eq!(log.recent("v1", now - 1), None, "the clock was set back");
        now += hours * HOUR;
    }
    log.record("v2", "new release", now).expect("record");
    assert_eq!(log.recent("v2", now + HOUR), None, "counts from one again");
    log.record("v2", "again", now).expect("record");
    log.clear().expect("clear");
    log.clear().expect("clear nothing");
    assert_eq!(log.recent("v2", now), None);
    std::fs::write(root.path().join("cache/failure.json"), "{").expect("damage the record");
    assert_eq!(log.recent("v2", now), None);
}

/// Two starts of mhc within the hour ask for the package once.
#[tokio::test]
async fn a_failed_automatic_update_is_not_downloaded_again_at_the_next_start() {
    use crate::native_update::{auto_update_at, pointer};
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let base = format!("http://{}", listener.local_addr().expect("address"));
    let requests = std::sync::Arc::new(AtomicUsize::new(0));
    let counted = requests.clone();
    let server = tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let _ = socket.read(&mut [0u8; 2048]).await;
            counted.fetch_add(1, SeqCst);
            let _ = socket
                .write_all(
                    b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .await;
        }
    });
    let release = |version: &str| Release {
        version: version.into(),
        tag: format!("v{version}"),
        asset_url: format!("{base}/package"),
        checksum_url: format!("{base}/checksum"),
        signature_url: None,
        asset_name: own_asset("linux-x86_64"),
    };
    let root = tempfile::tempdir().expect("install root");
    pointer::publish(root.path(), &pointer::Pointer::new("2026.1.1".into(), None))
        .expect("pointer");
    let log = FailureLog::at(root.path().join("failure.json"));
    let start = async |version: &str, now: u64| {
        auto_update_at(root.path(), &release(version), &log, now)
            .await
            .err()
            .expect("the update fails")
    };

    let first = start("9999.1.1", 1_000).await;
    let after_first = requests.load(SeqCst);
    assert!(after_first > 0);
    let second = start("9999.1.1", 1_060).await;
    assert_eq!(requests.load(SeqCst), after_first, "nothing is downloaded");
    assert!(second.contains(&first), "{second}");
    start("9999.1.2", 1_120).await;
    let after_new = requests.load(SeqCst);
    assert!(after_new > after_first, "a new release is tried at once");
    start("9999.1.2", 1_120 + 60 * 60).await;
    assert!(requests.load(SeqCst) > after_new, "it is tried again later");
    server.abort();
}

#[tokio::test]
async fn a_running_updater_is_not_recorded_as_a_failure() {
    use crate::native_update::{AutoUpdate, auto_update_at, lease::UpdateLease, pointer};

    let root = tempfile::tempdir().expect("install root");
    pointer::publish(root.path(), &pointer::Pointer::new("2026.1.1".into(), None))
        .expect("pointer");
    let _running = UpdateLease::acquire(root.path()).expect("update lease");
    let log = FailureLog::at(root.path().join("failure.json"));
    let release = Release {
        version: "9999.1.1".into(),
        tag: "v9999.1.1".into(),
        asset_url: "http://127.0.0.1:1/package".into(),
        checksum_url: "http://127.0.0.1:1/checksum".into(),
        signature_url: None,
        asset_name: own_asset("linux-x86_64"),
    };
    let result = auto_update_at(root.path(), &release, &log, 1_000).await;
    assert!(matches!(result, Ok(AutoUpdate::Busy)));
    assert_eq!(log.recent("v9999.1.1", 1_000), None);
}

mod signature_cases {
    use crate::native_update::signature::{FIRST_SIGNED_VERSION, SignatureError, verify_archive};

    const TEST_PUB: &str = include_str!("../../tests/fixtures/release-test-key/test.pub");
    const TEST_KEY: &str = include_str!("../../tests/fixtures/release-test-key/test.key");
    const SIGNED: &str = FIRST_SIGNED_VERSION;
    const OLD: &str = "2026.10.19.1";

    fn pubkey() -> String {
        TEST_PUB
            .lines()
            .nth(1)
            .expect("fixture public key line")
            .trim()
            .to_owned()
    }

    fn sign(bytes: &[u8]) -> String {
        let secret = minisign::SecretKeyBox::from_string(TEST_KEY)
            .and_then(|boxed| boxed.into_secret_key(Some(String::new())))
            .expect("fixture secret key");
        minisign::sign(
            None,
            &secret,
            std::io::Cursor::new(bytes),
            Some("mhc test"),
            None,
        )
        .expect("sign")
        .into_string()
    }

    fn archive(bytes: &[u8]) -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("mhc.tar.gz");
        std::fs::write(&path, bytes).expect("write archive");
        (dir, path)
    }

    #[test]
    fn valid_signature_is_accepted() {
        let (_dir, path) = archive(b"archive bytes");
        let key = pubkey();
        assert_eq!(
            verify_archive(
                Some(&key),
                &path,
                Some(&sign(b"archive bytes")),
                SIGNED,
                false
            ),
            Ok(())
        );
    }

    // `minisign -S -l` with the fixture key over b"archive bytes"; windows-x86_64 of v2026.11.01 shipped this mode.
    const LEGACY_SIGNATURE: &str = "untrusted comment: signature from minisign secret key\n\
        RWRI29mJoYqJ9pqZDXNIbFIn2Dih4i2HBDAL7wv5QLZi30sgf44TkgmEzRZFp2e5yHFtukDXfTWrGSl5JFnHocPUH/c+Nb427Ac=\n\
        trusted comment: mhc test legacy\n\
        9VhAr5CEzGNxtWF/EiWQNdX7m8OLtiSzczg938dyYF9b/Vl+wRmnpbuJtUCskMNM3B1tTeDPMT8/8+vyvaT7AA==\n";

    #[test]
    fn legacy_signature_is_accepted() {
        let (_dir, path) = archive(b"archive bytes");
        let key = pubkey();
        assert_eq!(
            verify_archive(Some(&key), &path, Some(LEGACY_SIGNATURE), SIGNED, false),
            Ok(())
        );
    }

    #[test]
    fn tampered_archive_with_legacy_signature_is_rejected() {
        let (_dir, path) = archive(b"archive bytez");
        let key = pubkey();
        let result = verify_archive(Some(&key), &path, Some(LEGACY_SIGNATURE), SIGNED, true);
        assert!(
            matches!(result, Err(SignatureError::Invalid(_))),
            "{result:?}"
        );
    }

    #[test]
    fn tampered_archive_is_rejected() {
        let signature = sign(b"archive bytes");
        let (_dir, path) = archive(b"archive bytez");
        let key = pubkey();
        let result = verify_archive(Some(&key), &path, Some(&signature), SIGNED, true);
        assert!(
            matches!(result, Err(SignatureError::Invalid(_))),
            "{result:?}"
        );
    }

    #[test]
    fn signature_from_a_different_key_is_rejected() {
        let pair = minisign::KeyPair::generate_unencrypted_keypair().expect("key pair");
        let other = minisign::sign(
            None,
            &pair.sk,
            std::io::Cursor::new(b"archive bytes"),
            None,
            None,
        )
        .expect("sign")
        .into_string();
        let (_dir, path) = archive(b"archive bytes");
        let key = pubkey();
        let result = verify_archive(Some(&key), &path, Some(&other), SIGNED, true);
        assert!(
            matches!(result, Err(SignatureError::Invalid(_))),
            "{result:?}"
        );
    }

    #[test]
    fn missing_signature_is_rejected_from_the_first_signed_version_on() {
        let (_dir, path) = archive(b"archive bytes");
        let key = pubkey();
        for version in [SIGNED, "9999.1.1"] {
            for allow in [false, true] {
                assert_eq!(
                    verify_archive(Some(&key), &path, None, version, allow),
                    Err(SignatureError::MissingSignature)
                );
            }
        }
    }

    #[test]
    fn missing_signature_before_the_first_signed_version_needs_allow_unsigned() {
        let (_dir, path) = archive(b"archive bytes");
        let key = pubkey();
        assert_eq!(
            verify_archive(Some(&key), &path, None, OLD, false),
            Err(SignatureError::UnsignedNotAllowed)
        );
        assert_eq!(verify_archive(Some(&key), &path, None, OLD, true), Ok(()));
    }

    #[test]
    fn a_build_without_a_key_refuses_every_update() {
        let (_dir, path) = archive(b"archive bytes");
        for allow in [false, true] {
            assert_eq!(
                verify_archive(None, &path, Some(&sign(b"archive bytes")), SIGNED, allow),
                Err(SignatureError::NoTrustRoot)
            );
            assert_eq!(
                verify_archive(None, &path, None, OLD, allow),
                Err(SignatureError::NoTrustRoot)
            );
        }
    }
}
