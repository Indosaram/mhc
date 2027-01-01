use maho_ext_config_reload::watch_engine::*;
use std::{sync::Arc, time::Duration};
#[tokio::test]
async fn injected_clock_and_event_source_gate_debounce_without_wall_time() {
    use maho_ext_config_reload::watch_event_source::{FsWatchEventSource, NativeEventCallback};
    use std::sync::Mutex;
    struct Clock {
        armed: tokio::sync::mpsc::UnboundedSender<tokio::time::Instant>,
        release: Arc<tokio::sync::Notify>,
    }
    impl WatchClock for Clock {
        fn now(&self) -> tokio::time::Instant {
            tokio::time::Instant::now()
        }
        fn sleep_until(
            &self,
            deadline: tokio::time::Instant,
        ) -> futures::future::BoxFuture<'static, ()> {
            assert!(self.armed.send(deadline).is_ok());
            let release = Arc::clone(&self.release);
            Box::pin(async move { release.notified().await })
        }
    }
    // Given
    let root = tempfile::tempdir().unwrap();
    let callback: Arc<Mutex<Option<NativeEventCallback>>> = Arc::default();
    let registered = Arc::clone(&callback);
    let source = FsWatchEventSource::with_factory(Arc::new(move |_, _, listener| {
        *registered.lock().unwrap() = Some(listener);
        Ok(Box::new(()))
    }));
    let mut engine = NativeWatchEngine::with_source(
        vec![WatchTarget {
            id: "fixture".into(),
            kind: WatchKind::Dir,
            path: root.path().into(),
            allow_list: None,
            filter: None,
        }],
        Arc::new(|error, _| panic!("{error}")),
        Duration::from_secs(100),
        source,
    )
    .unwrap();
    let (armed, mut timer) = tokio::sync::mpsc::unbounded_channel();
    let release = Arc::new(tokio::sync::Notify::new());
    engine.set_clock(Arc::new(Clock {
        armed,
        release: Arc::clone(&release),
    }));
    let path = root.path().join("settings.json");
    std::fs::write(&path, "{}").unwrap();
    {
        let mut callback = callback
            .lock()
            .expect("watch callback mutex must remain unpoisoned");
        let listener = callback
            .as_mut()
            .expect("watch factory must register the callback");
        listener(Ok(
            notify::Event::new(notify::EventKind::Any).add_path(path.clone())
        ));
    }
    // When
    let change = engine.next_change_async();
    tokio::pin!(change);
    tokio::select! {
        result = &mut change => panic!("debounce returned before clock release: {}", result.is_ok()),
        timer = timer.recv() => assert!(timer.is_some()),
    }
    release.notify_one();
    let actual = tokio::time::timeout(Duration::from_secs(5), &mut change)
        .await
        .unwrap()
        .unwrap();
    // Then
    assert_eq!(actual.created, [path]);
}

#[tokio::test]
async fn repeated_close_joins_the_original_pending_disposal() {
    // Given
    let root = tempfile::tempdir().unwrap();
    let mut engine = NativeWatchEngine::with_source(
        vec![WatchTarget {
            id: "fixture".into(),
            kind: WatchKind::Dir,
            path: root.path().into(),
            allow_list: None,
            filter: None,
        }],
        Arc::new(|error, _| panic!("{error}")),
        Duration::ZERO,
        maho_ext_config_reload::watch_event_source::FsWatchEventSource::default(),
    )
    .unwrap();
    let first = engine.close_async();
    // When
    let repeated = engine.close_async();
    tokio::time::timeout(Duration::from_secs(5), repeated)
        .await
        .unwrap()
        .unwrap();
    // Then
    use futures::FutureExt;
    assert_eq!(first.now_or_never(), Some(Ok(())));
}

#[tokio::test]
async fn async_native_events_use_signal_without_polling() {
    let root = tempfile::tempdir().unwrap();
    let mut engine = NativeWatchEngine::with_source(
        vec![WatchTarget {
            id: "fixture".into(),
            kind: WatchKind::DirRecursive,
            path: root.path().into(),
            allow_list: None,
            filter: None,
        }],
        Arc::new(|error, _| panic!("{error}")),
        Duration::ZERO,
        maho_ext_config_reload::watch_event_source::FsWatchEventSource::default(),
    )
    .unwrap();
    let path = root.path().join("settings.json");
    let staged = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(staged.path(), "{}").unwrap();
    std::fs::rename(staged.path(), &path).unwrap();
    let change = tokio::time::timeout(Duration::from_secs(5), engine.next_change_async())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(change.created, [path]);
    engine.close_async().await.unwrap();
    engine.close_async().await.unwrap();
}
#[test]
fn native_events_drive_hash_gated_changes() {
    let root = tempfile::tempdir().unwrap();
    let mut engine = NativeWatchEngine::with_debounce(
        vec![WatchTarget {
            id: "fixture".into(),
            kind: WatchKind::DirRecursive,
            path: root.path().into(),
            allow_list: None,
            filter: None,
        }],
        Arc::new(|error, _| panic!("{error}")),
        Duration::ZERO,
    )
    .unwrap();
    let file = root.path().join("settings.json");
    let staged = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(staged.path(), "{}").unwrap();
    std::fs::rename(staged.path(), &file).unwrap();
    let change = engine.next_change(Duration::from_secs(5)).unwrap();
    assert_eq!(change.created, [file]);
    engine.close().unwrap();
}
#[test]
fn native_config_change_reaches_validation_and_pending_registration() {
    use maho_ext_config_reload::{
        index::*, log::ConfigReloadLogger, routine_settings::refresh_settings_content_snapshots,
    };
    let root = tempfile::tempdir().unwrap();
    let settings = resolve_config_reload_settings(&serde_json::json!({}), &serde_json::json!({}));
    let targets = build_builtin_watch_targets(root.path(), root.path(), false, &settings, &[]);
    let watched = build_builtin_watch_targets(root.path(), root.path(), false, &settings, &[])
        .into_iter()
        .map(|active| active.target)
        .collect();
    let mut engine = NativeWatchEngine::with_debounce(
        watched,
        Arc::new(|error, _| panic!("{error}")),
        Duration::ZERO,
    )
    .unwrap();
    let mut contents = Default::default();
    refresh_settings_content_snapshots(&mut contents, root.path(), root.path());
    let path = root.path().join("keybindings.json");
    let staged = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(staged.path(), "{\"fixture\":\"ctrl+x\"}").unwrap();
    std::fs::rename(staged.path(), &path).unwrap();
    let change = engine.next_change(Duration::from_secs(5)).unwrap();
    let mut logger = ConfigReloadLogger::new(root.path(), None).unwrap();
    let paths = significant_changed_paths(
        &change.changed_paths,
        &engine.engine.get_baseline_snapshot(),
        &mut contents,
        root.path(),
        root.path(),
        &mut logger,
    );
    let groups = group_changed_paths(&paths, &targets, &[]);
    assert!(validate_builtin_paths(&groups["builtin"], root.path(), root.path()).is_empty());
    let mut pending = PendingChanges::default();
    pending.add("builtin", &groups["builtin"]);
    assert_eq!(pending.snapshot()[0].paths, [path]);
    assert_eq!(
        reload_admission(pending.is_empty(), false, true, false, false, true),
        ReloadAdmission::ProbeVeto
    );
    engine.close().unwrap();
}

/// A watched `.omo` and the config file inside it can arrive in separate batches: the directory's
/// event alone is a bare directory change, and the file may be written after the directory was
/// scanned but before its own watch exists, so no event ever names it. The engine must still report
/// that file. The fake watcher writes the file at the moment the directory's watch is created, the
/// latest point the race allows, and never raises an event for it.
#[tokio::test]
async fn file_written_before_a_new_directory_watch_is_still_reported() {
    use maho_ext_config_reload::watch_event_source::{FsWatchEventSource, NativeEventCallback};
    use std::{collections::BTreeMap, path::PathBuf, sync::Mutex};
    let root = tempfile::tempdir().unwrap();
    let omo = root.path().join(".omo");
    let config = omo.join("omo.jsonc");
    let callbacks: Arc<Mutex<BTreeMap<PathBuf, NativeEventCallback>>> = Arc::default();
    let registered = Arc::clone(&callbacks);
    let late_config = config.clone();
    let source = FsWatchEventSource::with_factory(Arc::new(move |path, _, listener| {
        if path.file_name().is_some_and(|name| name == ".omo") {
            std::fs::write(&late_config, "{}")?;
        }
        registered
            .lock()
            .unwrap()
            .insert(path.to_path_buf(), listener);
        Ok(Box::new(()))
    }));
    let target = WatchTarget {
        id: "fixture".into(),
        kind: WatchKind::DirRecursive,
        path: root.path().into(),
        allow_list: Some(vec![".omo".into()]),
        filter: None,
    };
    let mut engine = NativeWatchEngine::with_source(
        vec![target],
        Arc::new(|error, _| panic!("{error}")),
        Duration::ZERO,
        source,
    )
    .unwrap();
    std::fs::create_dir(&omo).unwrap();
    {
        let mut callbacks = callbacks.lock().unwrap();
        let listener = callbacks
            .get_mut(root.path())
            .expect("root watch registered");
        listener(Ok(notify::Event::new(notify::EventKind::Create(
            notify::event::CreateKind::Folder,
        ))
        .add_path(omo.clone())));
    }
    let directory = tokio::time::timeout(Duration::from_secs(5), engine.next_change_async())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(directory.changed_paths, std::slice::from_ref(&omo));
    assert_eq!(directory.directories, std::slice::from_ref(&omo));
    let file = tokio::time::timeout(Duration::from_secs(5), engine.next_change_async())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(file.created, [config]);
    assert!(file.directories.is_empty());
    engine.close_async().await.unwrap();
}

#[tokio::test]
async fn native_watch_catches_in_place_write_atomic_rename_delete_recreate_and_late_parent() {
    let root = tempfile::tempdir().unwrap();
    let user_dir = root.path().join("home").join(".omo");
    let project_dir = root.path().join("project");
    std::fs::create_dir_all(&user_dir).unwrap();
    std::fs::create_dir_all(&project_dir).unwrap();

    let user_cfg = user_dir.join("omo.jsonc");
    std::fs::write(&user_cfg, "{\"v\":1}").unwrap();

    let mut engine = NativeWatchEngine::with_source(
        vec![
            WatchTarget {
                id: "user".into(),
                kind: WatchKind::Dir,
                path: user_dir.clone(),
                allow_list: Some(vec!["omo.jsonc".into()]),
                filter: None,
            },
            WatchTarget {
                id: "project".into(),
                kind: WatchKind::DirRecursive,
                path: project_dir.clone(),
                allow_list: Some(vec![".omo".into()]),
                filter: None,
            },
        ],
        Arc::new(|error, _| panic!("{error}")),
        Duration::ZERO,
        maho_ext_config_reload::watch_event_source::FsWatchEventSource::default(),
    )
    .unwrap();

    // 1. In-place write on user config
    std::fs::write(&user_cfg, "{\"v\":2}").unwrap();
    let change = tokio::time::timeout(Duration::from_secs(5), engine.next_change_async())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(change.changed_paths, std::slice::from_ref(&user_cfg));

    // 2. Atomic rename on user config
    let tmp = user_dir.join(".omo.jsonc.tmp");
    std::fs::write(&tmp, "{\"v\":3}").unwrap();
    std::fs::rename(&tmp, &user_cfg).unwrap();
    let change = tokio::time::timeout(Duration::from_secs(5), engine.next_change_async())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(change.changed_paths, std::slice::from_ref(&user_cfg));

    // 3. Delete and recreate on user config
    std::fs::remove_file(&user_cfg).unwrap();
    let deleted = tokio::time::timeout(Duration::from_secs(5), engine.next_change_async())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(deleted.deleted, std::slice::from_ref(&user_cfg));

    std::fs::write(&user_cfg, "{\"v\":4}").unwrap();
    let recreated = tokio::time::timeout(Duration::from_secs(5), engine.next_change_async())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(recreated.created, std::slice::from_ref(&user_cfg));

    // 4. Parent directory that does not exist yet and appears later (project/.omo/omo.jsonc)
    let project_omo = project_dir.join(".omo");
    let project_cfg = project_omo.join("omo.jsonc");
    std::fs::create_dir(&project_omo).unwrap();
    let mut saw_project_cfg = false;
    let first = tokio::time::timeout(Duration::from_secs(5), engine.next_change_async())
        .await
        .unwrap()
        .unwrap();
    assert!(first.changed_paths.contains(&project_omo));
    std::fs::write(&project_cfg, "{\"project\":true}").unwrap();
    let second = tokio::time::timeout(Duration::from_secs(5), engine.next_change_async())
        .await
        .unwrap()
        .unwrap();
    if second.created.contains(&project_cfg) {
        saw_project_cfg = true;
    }
    assert!(
        saw_project_cfg,
        "project config inside late parent must be detected"
    );

    engine.close_async().await.unwrap();
}

#[cfg(unix)]
#[test]
fn native_watch_delivers_permission_change_and_symlinked_config_events() {
    use maho_ext_config_reload::watch_event_source::FsWatchEventSource;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::sync::mpsc;

    let root = tempfile::tempdir().unwrap();
    let real_dir = root.path().join("real");
    let linked_dir = root.path().join("linked");
    std::fs::create_dir(&real_dir).unwrap();
    symlink(&real_dir, &linked_dir).unwrap();

    let cfg = real_dir.join("omo.jsonc");
    std::fs::write(&cfg, "{\"ok\":true}").unwrap();

    let (tx, rx) = mpsc::channel();
    let source = FsWatchEventSource::default();
    let mut sub = source
        .subscribe(
            linked_dir.clone(),
            false,
            Arc::new(move |kind, name| {
                let _ = tx.send((kind.to_owned(), name));
            }),
            Arc::new(|error, _| panic!("{error}")),
        )
        .unwrap();
    sub.ready().unwrap();

    // Permission change (chmod) must trigger an event via IN_ATTRIB.
    std::fs::set_permissions(&cfg, std::fs::Permissions::from_mode(0o600)).unwrap();
    let mut saw_attrib = false;
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while std::time::Instant::now() < deadline {
        if let Ok((_, Some(name))) = rx.recv_timeout(Duration::from_millis(200))
            && name == std::path::Path::new("omo.jsonc")
        {
            saw_attrib = true;
            break;
        }
    }
    assert!(saw_attrib, "permission change must trigger watch callback");

    // Replacing a symlinked config file in the watched directory must trigger an event.
    let target_a = root.path().join("target_a.jsonc");
    let target_b = root.path().join("target_b.jsonc");
    std::fs::write(&target_a, "{\"a\":1}").unwrap();
    std::fs::write(&target_b, "{\"b\":2}").unwrap();
    let link_cfg = real_dir.join("linked.jsonc");
    symlink(&target_a, &link_cfg).unwrap();
    let tmp_link = real_dir.join(".linked.tmp");
    symlink(&target_b, &tmp_link).unwrap();
    std::fs::rename(&tmp_link, &link_cfg).unwrap();

    let mut saw_symlink_swap = false;
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while std::time::Instant::now() < deadline {
        if let Ok((_, Some(name))) = rx.recv_timeout(Duration::from_millis(200))
            && name == std::path::Path::new("linked.jsonc")
        {
            saw_symlink_swap = true;
            break;
        }
    }
    assert!(
        saw_symlink_swap,
        "atomic symlink replacement must trigger watch callback"
    );

    sub.close().unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn opens_alone_cause_no_callback_and_subsequent_config_creation_is_noticed() {
    use maho_ext_config_reload::watch_event_source::FsWatchEventSource;
    use std::sync::mpsc;

    let root = tempfile::tempdir().unwrap();
    let probe = root.path().join("probe.txt");
    std::fs::write(&probe, "hello").unwrap();

    // Part 1: Verify raw FsWatchEventSource callbacks receive zero events for thousands of opens
    // before a sentinel file creation arrives in FIFO order on the same inotify watch.
    let (tx, rx) = mpsc::channel();
    let source = FsWatchEventSource::default();
    let mut sub = source
        .subscribe(
            root.path().to_path_buf(),
            false,
            Arc::new(move |kind, name| {
                let _ = tx.send((kind.to_owned(), name));
            }),
            Arc::new(|error, _| panic!("{error}")),
        )
        .unwrap();
    sub.ready().unwrap();

    for _ in 0..3_000 {
        let _file = std::fs::File::open(&probe).unwrap();
    }

    let sentinel = root.path().join("sentinel.json");
    std::fs::write(&sentinel, "{}").unwrap();

    let mut saw_sentinel = false;
    let mut probe_callbacks = 0usize;
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while std::time::Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        match rx.recv_timeout(remaining) {
            Ok((_, Some(name))) if name == std::path::Path::new("sentinel.json") => {
                saw_sentinel = true;
                break;
            }
            Ok((_, Some(name))) if name == std::path::Path::new("probe.txt") => {
                probe_callbacks += 1;
            }
            Ok(_) => {}
            Err(_) => break,
        }
    }
    assert!(saw_sentinel, "sentinel creation must be delivered");
    assert_eq!(
        probe_callbacks, 0,
        "read-only opens alone must not trigger watch callbacks"
    );
    sub.close().unwrap();

    // Part 2: Verify NativeWatchEngine still detects a newly created config after thousands of opens.
    let mut engine = NativeWatchEngine::with_source(
        vec![WatchTarget {
            id: "fixture".into(),
            kind: WatchKind::Dir,
            path: root.path().into(),
            allow_list: Some(vec!["settings.json".into()]),
            filter: None,
        }],
        Arc::new(|error, _| panic!("{error}")),
        Duration::ZERO,
        FsWatchEventSource::default(),
    )
    .unwrap();

    for _ in 0..3_000 {
        let _file = std::fs::File::open(&probe).unwrap();
    }

    let config = root.path().join("settings.json");
    std::fs::write(&config, "{\"ok\":true}").unwrap();

    let change = tokio::time::timeout(Duration::from_secs(5), engine.next_change_async())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(change.created, [config]);
    engine.close_async().await.unwrap();
}
