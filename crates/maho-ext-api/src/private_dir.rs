//! Owner-only cache folders for content the permission system may trust (bundled skills).

use std::path::Path;

/// Create `dir` (mode 0700 on unix) unless it already exists as a real directory owned by this user
/// with no group or other write access. A symlink or any other non-directory in its place is
/// refused (`None`): whoever planted it would control what is written and later trusted there.
pub fn create_private_dir(dir: &Path) -> Option<()> {
    // `symlink_metadata` describes the path itself, so a symlink can never pass for the folder.
    if let Ok(metadata) = std::fs::symlink_metadata(dir) {
        return private_dir_of_this_user(&metadata);
    }
    let builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    let mut builder = builder;
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(dir).ok()?;
    // What was just created is checked the same way, so a competing creator cannot slip in.
    private_dir_of_this_user(&std::fs::symlink_metadata(dir).ok()?)
}

/// An existing directory is only trusted when this user owns it and no other account can write
/// into it; anything else fails closed.
#[cfg(unix)]
fn private_dir_of_this_user(metadata: &std::fs::Metadata) -> Option<()> {
    use std::os::unix::fs::MetadataExt;
    let trusted = metadata.file_type().is_dir()
        && metadata.uid() == effective_uid()
        && metadata.mode() & 0o022 == 0;
    trusted.then_some(())
}

/// Unix ownership and mode are checked; other platforms keep the historical behaviour.
#[cfg(not(unix))]
fn private_dir_of_this_user(metadata: &std::fs::Metadata) -> Option<()> {
    metadata.file_type().is_dir().then_some(())
}

/// This process's effective uid, resolved once: the owner of any directory it creates.
#[cfg(unix)]
fn effective_uid() -> u32 {
    static EUID: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *EUID.get_or_init(|| {
        // std exposes no geteuid, and the crate may not link libc directly. A file this process
        // creates is owned by its effective uid, which is exact even after a setuid transition;
        // `/proc/self` covers Linux when the temp dir is not writable. Without either, no directory
        // can match, so the check fails closed.
        probe_created_uid()
            .or_else(|| {
                use std::os::unix::fs::MetadataExt;
                std::fs::metadata("/proc/self")
                    .ok()
                    .map(|metadata| metadata.uid())
            })
            .unwrap_or(u32::MAX)
    })
}

/// Owner of a file this process creates and immediately removes.
#[cfg(unix)]
fn probe_created_uid() -> Option<u32> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let path = std::env::temp_dir().join(format!(
        ".maho-private-dir-uid-{}-{:?}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?
            .as_nanos()
    ));
    let probe = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
        .ok()?;
    let uid = probe.metadata().ok().map(|metadata| metadata.uid());
    drop(probe);
    let _ = std::fs::remove_file(&path);
    uid
}
