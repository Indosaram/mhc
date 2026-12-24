use maho_cli::utils::tools_manager::*;
#[test]
fn local_tool_wins_and_assets_follow_platform_architecture() {
    let directory = tempfile::tempdir().unwrap();
    let binary = directory.path().join("fd");
    std::fs::write(&binary, b"").unwrap();
    assert_eq!(
        get_tool_path_in(Tool::Fd, directory.path(), &Default::default(), "linux"),
        Some(binary.to_string_lossy().into_owned())
    );
    assert_eq!(
        asset_name(Tool::Fd, "darwin", "arm64").as_deref(),
        Some("fd-v10.5.2-aarch64-apple-darwin.tar.gz")
    );
    assert!(asset_name(Tool::Rg, "android", "arm64").is_none());
}
#[test]
fn every_downloadable_asset_has_a_recorded_checksum() {
    for tool in [Tool::Fd, Tool::Rg] {
        for platform in ["darwin", "linux", "win32"] {
            for architecture in ["arm64", "x64"] {
                let asset = asset_name(tool, platform, architecture).unwrap();
                assert!(asset_sha256(&asset).is_some(), "{asset}");
            }
        }
    }
}
#[tokio::test]
async fn archive_installs_nested_binary_and_removes_owned_artifacts() {
    let directory = tempfile::tempdir().unwrap();
    let source = tempfile::tempdir().unwrap();
    std::fs::create_dir(source.path().join("nested")).unwrap();
    std::fs::write(source.path().join("nested/fd"), b"binary").unwrap();
    let archive = directory.path().join("fd-test.tar.gz");
    assert!(
        std::process::Command::new("tar")
            .args(["czf"])
            .arg(&archive)
            .arg("-C")
            .arg(source.path())
            .arg("nested")
            .status()
            .unwrap()
            .success()
    );
    let binary = install_archive(&archive, directory.path(), "fd", "fd-test.tar.gz", "linux")
        .await
        .unwrap();
    assert_eq!(std::fs::read(binary).unwrap(), b"binary");
    assert!(!archive.exists());
    assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);
}
#[tokio::test]
async fn offline_tool_lookup_emits_warning_without_network() {
    let directory = tempfile::tempdir().unwrap();
    let env = std::collections::BTreeMap::from([("MAHO_OFFLINE".to_owned(), "yes".to_owned())]);
    let mut statuses = Vec::new();
    assert!(
        ensure_tool_in(Tool::Fd, directory.path(), &env, "linux", "x64", |status| {
            statuses.push(status)
        })
        .await
        .is_none()
    );
    assert_eq!(statuses.len(), 1);
    assert_eq!(statuses[0].kind, "warning");
}

// senpi `test/tools-manager.test.ts` (pin 903b8336), one case per upstream `it`.
#[tokio::test]
async fn ensure_tool_reports_status_through_a_callback_without_writing_to_the_console() {
    let directory = tempfile::tempdir().unwrap();
    let env = std::collections::BTreeMap::from([
        ("PATH".to_owned(), String::new()),
        ("PI_OFFLINE".to_owned(), "1".to_owned()),
    ]);
    let mut statuses = Vec::new();
    assert!(
        ensure_tool_in(Tool::Fd, directory.path(), &env, "linux", "x64", |status| {
            statuses.push((status.kind, status.message))
        })
        .await
        .is_none()
    );
    assert_eq!(
        statuses,
        [(
            "warning",
            "fd not found. Offline mode enabled, skipping download.".to_owned()
        )]
    );
}

struct FakeFetch<F>(F);
impl<F: Fn(ToolFetchRequest) -> Result<ToolFetchResponse, ToolFetchError> + Send + Sync> ToolFetch
    for FakeFetch<F>
{
    fn fetch(
        &self,
        request: ToolFetchRequest,
    ) -> futures::future::BoxFuture<'_, Result<ToolFetchResponse, ToolFetchError>> {
        let result = (self.0)(request);
        Box::pin(async move { result })
    }
}

#[tokio::test]
async fn ensure_tool_refuses_an_archive_whose_checksum_is_not_the_recorded_one() {
    use futures::StreamExt;
    let directory = tempfile::tempdir().unwrap();
    let env = std::collections::BTreeMap::from([("PATH".to_owned(), String::new())]);
    let source = tempfile::tempdir().unwrap();
    std::fs::write(source.path().join("fd"), b"tampered").unwrap();
    let archive = source.path().join("fd.tar.gz");
    assert!(
        std::process::Command::new("tar")
            .arg("czf")
            .arg(&archive)
            .arg("-C")
            .arg(source.path())
            .arg("fd")
            .status()
            .unwrap()
            .success()
    );
    let bytes = std::fs::read(&archive).unwrap();
    let fetch = FakeFetch(
        |_: ToolFetchRequest| -> Result<ToolFetchResponse, ToolFetchError> {
            Ok(ToolFetchResponse {
                status: 200,
                body: futures::stream::iter([Ok(bytes.clone())]).boxed(),
            })
        },
    );
    let mut statuses = Vec::new();
    assert!(
        ensure_tool_with(
            &fetch,
            Tool::Fd,
            directory.path(),
            &env,
            "linux",
            "x64",
            |status| statuses.push((status.kind, status.message))
        )
        .await
        .is_none()
    );
    assert_eq!(statuses[1].0, "warning");
    assert!(
        statuses[1].1.contains("Checksum mismatch"),
        "{}",
        statuses[1].1
    );
    assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 0);
}

#[derive(Debug)]
struct FetchFailed(std::io::Error);
impl std::fmt::Display for FetchFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("fetch failed")
    }
}
impl std::error::Error for FetchFailed {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.0)
    }
}

#[tokio::test]
async fn ensure_tool_surfaces_the_error_cause_chain_when_a_download_fails() {
    let directory = tempfile::tempdir().unwrap();
    let env = std::collections::BTreeMap::from([("PATH".to_owned(), String::new())]);
    let fetch = FakeFetch(
        |_: ToolFetchRequest| -> Result<ToolFetchResponse, ToolFetchError> {
            Err(Box::new(FetchFailed(std::io::Error::other(
                "connect ETIMEDOUT 140.82.113.3:443",
            ))) as ToolFetchError)
        },
    );
    let mut statuses = Vec::new();
    assert!(
        ensure_tool_with(
            &fetch,
            Tool::Fd,
            directory.path(),
            &env,
            "linux",
            "x64",
            |status| statuses.push((status.kind, status.message))
        )
        .await
        .is_none()
    );
    assert_eq!(
        statuses,
        [
            ("info", "fd not found. Downloading...".to_owned()),
            (
                "warning",
                "Failed to download fd: fetch failed: connect ETIMEDOUT 140.82.113.3:443"
                    .to_owned()
            ),
        ]
    );
}
