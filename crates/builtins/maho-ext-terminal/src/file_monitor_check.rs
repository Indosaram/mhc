//! Port of senpi `terminal/file-monitor-check.ts`: one check pass of a file watch - re-prove the
//! target's identity (the parent unchanged, the same inode) without open(2) on a path component,
//! digest it, and decide whether the watched event happened. The watch settles on a failed proof
//! and fires (then completes) on its event. A file that Windows reports as held or still being
//! written is not a failed proof: the next poll looks again, until the watch's own deadline.
use crate::durable_file::FileObservation;
use crate::file_monitor::realpath_without_open;
use crate::file_monitor_record::FileMonitorRecord;
use crate::terminal_manifest_model::FileEvent;

/// Upstream `FileCheckActions`: what a check pass decided.
#[derive(Debug, PartialEq, Eq)]
pub enum FileCheckOutcome {
    /// Nothing happened (or the watch is paused or settled).
    Quiet,
    /// The watched event happened: emit this line, then complete the watch.
    Fire(String),
}

/// Whether another process holds the file open or locked (ERROR_SHARING_VIOLATION,
/// ERROR_LOCK_VIOLATION). Unlike `maho_support::is_sharing_violation` this leaves out
/// ERROR_ACCESS_DENIED: a file that may never be read must end the watch.
fn is_held(windows: bool, error: &std::io::Error) -> bool {
    windows && matches!(error.raw_os_error(), Some(32 | 33))
}

/// `checkFileOnce`: an `Err` is a failed identity proof; the caller settles the watch with
/// `watcher error: <error>`.
pub fn check_file_once(record: &mut FileMonitorRecord) -> std::io::Result<FileCheckOutcome> {
    check_file_once_with(
        record,
        cfg!(windows),
        crate::durable_file::file_checkpoint_with_identity,
    )
}

/// [`check_file_once`] with a given platform and look at the file (tests).
fn check_file_once_with(
    record: &mut FileMonitorRecord,
    windows: bool,
    observe: impl FnOnce(&std::path::Path, Option<(f64, f64)>) -> std::io::Result<FileObservation>,
) -> std::io::Result<FileCheckOutcome> {
    if record.paused || record.settled {
        return Ok(FileCheckOutcome::Quiet);
    }
    let raw_parent = record.path.parent().expect("registered file parent");
    if realpath_without_open(raw_parent) != record.parent {
        return Err(std::io::Error::other(format!(
            "monitored parent changed: {}",
            raw_parent.display()
        )));
    }
    let current = match observe(&record.path, Some(record.identity)) {
        Ok(observation) if observation.writing => return Ok(FileCheckOutcome::Quiet),
        Ok(observation) => observation.checkpoint,
        Err(error) if is_held(windows, &error) => return Ok(FileCheckOutcome::Quiet),
        Err(error) => return Err(error),
    };
    let changed = match record.event {
        FileEvent::Create => !record.checkpoint.present && current.present,
        FileEvent::Modify => {
            record.checkpoint.present
                && current.present
                && (record.checkpoint.mtime_ms != current.mtime_ms
                    || record.checkpoint.size != current.size
                    || record.checkpoint.digest != current.digest)
        }
    };
    if !record.checkpoint.present && current.present {
        record.identity = (current.dev, current.ino);
    }
    record.checkpoint = current;
    if !changed {
        return Ok(FileCheckOutcome::Quiet);
    }
    let event = match record.event {
        FileEvent::Create => "create",
        FileEvent::Modify => "modify",
    };
    Ok(FileCheckOutcome::Fire(format!(
        "{event} {}",
        record.path.display()
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::file_monitor::FileMonitor;

    #[test]
    fn a_modify_pass_fires_once_on_a_content_change_and_is_quiet_otherwise() -> std::io::Result<()>
    {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("watched");
        std::fs::write(&path, b"before")?;
        let mut record = FileMonitor::register(
            "watch_1".into(),
            "modified".into(),
            &path,
            FileEvent::Modify,
            None,
        )?;
        assert_eq!(check_file_once(&mut record)?, FileCheckOutcome::Quiet);
        std::fs::write(&path, b"after!")?;
        assert_eq!(
            check_file_once(&mut record)?,
            FileCheckOutcome::Fire(format!("modify {}", path.display()))
        );
        record.settled = true;
        std::fs::write(&path, b"again!!")?;
        assert_eq!(check_file_once(&mut record)?, FileCheckOutcome::Quiet);
        Ok(())
    }

    #[test]
    fn a_held_file_is_quiet_and_fires_once_after_its_release() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("watched");
        let mut record = FileMonitor::register(
            "watch_1".into(),
            "created".into(),
            &path,
            FileEvent::Create,
            None,
        )?;
        std::fs::write(&path, b"done")?;
        for code in [32, 33] {
            let outcome = check_file_once_with(&mut record, true, |_, _| {
                Err(std::io::Error::from_raw_os_error(code))
            })?;
            assert_eq!(outcome, FileCheckOutcome::Quiet);
            assert!(!record.checkpoint.present);
        }
        let outcome = check_file_once_with(&mut record, true, |path, identity| {
            crate::durable_file::file_checkpoint_with_identity(path, identity).map(|observation| {
                FileObservation {
                    writing: true,
                    ..observation
                }
            })
        })?;
        assert_eq!(outcome, FileCheckOutcome::Quiet);
        assert!(!record.checkpoint.present);
        assert_eq!(
            check_file_once(&mut record)?,
            FileCheckOutcome::Fire(format!("create {}", path.display()))
        );
        assert_eq!(check_file_once(&mut record)?, FileCheckOutcome::Quiet);
        Ok(())
    }

    /// Access denied on Windows, and elsewhere the unrelated errors that share the lock codes.
    #[test]
    fn an_unreadable_file_ends_with_its_error() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let mut record = FileMonitor::register(
            "watch_1".into(),
            "created".into(),
            &dir.path().join("watched"),
            FileEvent::Create,
            None,
        )?;
        for (windows, code) in [(true, 5), (false, 32), (false, 33)] {
            let error = check_file_once_with(&mut record, windows, |_, _| {
                Err(std::io::Error::from_raw_os_error(code))
            })
            .expect_err("an unreadable file");
            assert_eq!(error.raw_os_error(), Some(code));
        }
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn a_real_windows_lock_delays_the_event_until_it_is_released() -> std::io::Result<()> {
        use std::io::Write;
        use std::os::windows::fs::OpenOptionsExt;
        let dir = tempfile::tempdir()?;
        for whole_file in [true, false] {
            let path = dir.path().join(format!("watched-{whole_file}"));
            std::fs::write(&path, b"before")?;
            let mut watch = FileMonitor::register(
                "watch_1".into(),
                "modified".into(),
                &path,
                FileEvent::Modify,
                None,
            )?;
            let mut options = std::fs::OpenOptions::new();
            options.write(true);
            if whole_file {
                options.share_mode(0);
            }
            let mut writer = options.open(&path)?;
            if !whole_file {
                writer.lock()?;
            }
            writer.write_all(b"after!")?;
            assert!(watch.check()?.is_empty());
            assert!(!watch.settled);
            if !whole_file {
                // Closing alone may release the range lock later.
                writer.unlock()?;
            }
            drop(writer);
            assert_eq!(watch.check()?.len(), 2);
            assert!(watch.check()?.is_empty());
        }
        Ok(())
    }
}
