mod archive;
mod download;
pub mod install;
mod layout;
mod lease;
pub(crate) mod manifest;
mod pointer;
pub mod release;
mod retention;
pub mod signature;

pub enum AutoUpdate {
    Installed(install::Installed),
    /// This build cannot update itself unattended (not a versioned release install, or no release key
    /// to verify with), so the user is pointed at `mhc update` instead.
    Unsupported,
    /// Another updater holds the install root.
    Busy,
}

/// Auto-update to `release` in the background. A release whose installation failed is not downloaded again
/// for a while; until then its last error is returned.
pub async fn auto_update(release: &release::Release) -> Result<AutoUpdate, String> {
    if signature::RELEASE_PUBKEY.is_none() {
        return Ok(AutoUpdate::Unsupported);
    }
    let Ok(layout) = layout::Layout::current() else {
        return Ok(AutoUpdate::Unsupported);
    };
    let failures = release::FailureLog::updates();
    auto_update_at(&layout.root, release, &failures, release::unix_now()).await
}

async fn auto_update_at(
    root: &std::path::Path,
    release: &release::Release,
    failures: &release::FailureLog,
    now: u64,
) -> Result<AutoUpdate, String> {
    if let Some(error) = failures.recent(&release.tag, now) {
        return Err(format!(
            "{error} (from an earlier attempt; mhc tries again later)"
        ));
    }
    match install::install_unattended(root, release).await {
        Ok(Some(mut installed)) => {
            installed.warnings.extend(failures.clear().err());
            Ok(AutoUpdate::Installed(installed))
        }
        Ok(None) => Ok(AutoUpdate::Busy),
        Err(error) => Err(remember(failures, &release.tag, error, now).await),
    }
}

/// Records `error` and returns it, with the reason when it could not be recorded.
async fn remember(failures: &release::FailureLog, tag: &str, error: String, now: u64) -> String {
    let recorded = {
        let (failures, tag, error) = (failures.clone(), tag.to_owned(), error.clone());
        install::blocking(move || failures.record(&tag, &error, now)).await
    };
    match recorded {
        Ok(()) => error,
        Err(unrecorded) => format!("{error}; {unrecorded}"),
    }
}

/// Installs the root launcher that the current package carries. An mhc from before launchers were updated
/// switched to this version without it, so a session does this once at startup.
pub async fn auto_refresh_launcher() -> Result<(), String> {
    let Ok(layout) = layout::Layout::current() else {
        return Ok(());
    };
    let failures = release::FailureLog::launcher();
    let now = release::unix_now();
    if failures.recent(&layout.version, now).is_some() {
        return Ok(());
    }
    match install::refresh_launcher(&layout.root).await {
        Ok(true) => failures.clear(),
        Ok(false) => Ok(()),
        Err(error) => Err(remember(&failures, &layout.version, error, now).await),
    }
}

fn warn(warning: &str) {
    maho_core::output_guard::maho_write_stderr(&format!("warning: {warning}\n"));
}

/// `mhc update`. With `force` the latest release is downloaded and verified even when it is installed, and
/// what is damaged in the installed copy is replaced. Never installs an older version.
pub async fn update(force: bool, allow_unsigned: bool) -> Result<(), String> {
    use std::cmp::Ordering;
    let current = release::installed_version()?;
    let latest = release::latest().await?;
    let order = release::compare_versions(&latest.version, &current)?;
    if force && order == Ordering::Less {
        return Err(format!(
            "the latest release, mhc {}, is older than the installed mhc {current}; nothing was changed",
            latest.version
        ));
    }
    if !force && order != Ordering::Greater {
        maho_core::output_guard::maho_write_stdout(&format!("mhc {current} is up to date.\n"));
        if let Ok(layout) = layout::Layout::current()
            && let Err(error) = install::refresh_launcher(&layout.root).await
        {
            warn(&error);
        }
        return Ok(());
    }
    if let Err(error) = release::FailureLog::updates().clear() {
        warn(&error);
    }
    let installed = install::install(&latest, allow_unsigned).await?;
    for warning in &installed.warnings {
        warn(warning);
    }
    let version = &installed.version;
    maho_core::output_guard::maho_write_stdout(&if order == Ordering::Greater {
        format!(
            "Installed mhc {version}. New sessions will use it; running sessions keep their current version.\n"
        )
    } else if installed.changed {
        format!("Repaired mhc {version}.\n")
    } else {
        format!("mhc {version} verified; nothing to repair.\n")
    });
    Ok(())
}
