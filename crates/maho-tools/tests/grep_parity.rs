use maho_tools::{
    definition::AbortSignal,
    grep::{engine::*, rg_engine},
};

#[tokio::test]
async fn ripgrep_batch_admits_ordered_files_at_cap() {
    let directory = tempfile::tempdir().unwrap();
    for name in ["c", "a", "b"] {
        std::fs::write(directory.path().join(name), "needle\nneedle\n").unwrap();
    }
    let result = rg_engine::search(
        GrepEngineRequest {
            pattern: "needle".into(),
            cwd: directory.path().to_string_lossy().into_owned(),
            paths: vec![directory.path().to_string_lossy().into_owned()],
            mode: Some(GrepMode::Files),
            max_count: Some(2),
            ..Default::default()
        },
        &AbortSignal::default(),
    )
    .await
    .unwrap();
    assert_eq!(
        result
            .file_counts
            .iter()
            .map(|file| file.path.as_str())
            .collect::<Vec<_>>(),
        ["a", "b"]
    );
    assert_eq!(result.files_searched, 2);
    assert!(result.limit_reached);
}

#[tokio::test]
async fn ripgrep_batch_keeps_context_with_each_file() {
    let directory = tempfile::tempdir().unwrap();
    for name in ["b", "a"] {
        std::fs::write(directory.path().join(name), "before\nneedle\nafter\n").unwrap();
    }
    let result = rg_engine::search(
        GrepEngineRequest {
            pattern: "needle".into(),
            cwd: directory.path().to_string_lossy().into_owned(),
            paths: vec![directory.path().to_string_lossy().into_owned()],
            context_before: Some(1),
            context_after: Some(1),
            ..Default::default()
        },
        &AbortSignal::default(),
    )
    .await
    .unwrap();
    assert_eq!(result.counts.matches, Some(2));
    assert_eq!(result.matches.len(), 6);
    assert!(result.matches[..3].iter().all(|row| row.path == "a"));
    assert!(result.matches[3..].iter().all(|row| row.path == "b"));
}

#[tokio::test]
async fn ripgrep_merges_a_segment_that_takes_several_descriptor_launches() {
    // More files than one rg launch carries descriptors for, all in one ordered segment.
    let directory = tempfile::tempdir().unwrap();
    for index in 0..450 {
        std::fs::write(
            directory.path().join(format!("f{index:03}.txt")),
            format!("needle {index}\n"),
        )
        .unwrap();
    }
    let result = rg_engine::search(
        GrepEngineRequest {
            pattern: "needle".into(),
            cwd: directory.path().to_string_lossy().into_owned(),
            paths: vec![directory.path().to_string_lossy().into_owned()],
            mode: Some(GrepMode::Files),
            ..Default::default()
        },
        &AbortSignal::default(),
    )
    .await
    .unwrap();
    let names: Vec<_> = result
        .file_counts
        .iter()
        .map(|file| file.path.clone())
        .collect();
    assert_eq!(
        names,
        (0..450)
            .map(|index| format!("f{index:03}.txt"))
            .collect::<Vec<_>>()
    );
    assert_eq!(
        (result.files_searched, result.files_total),
        (450, Some(450))
    );
}

#[tokio::test]
async fn ripgrep_reports_invalid_pattern_for_empty_corpus() {
    let directory = tempfile::tempdir().unwrap();
    let result = rg_engine::search(
        GrepEngineRequest {
            pattern: "[".into(),
            cwd: directory.path().to_string_lossy().into_owned(),
            paths: vec![directory.path().to_string_lossy().into_owned()],
            ..Default::default()
        },
        &AbortSignal::default(),
    )
    .await;
    assert!(matches!(result, Err(GrepEngineError::InvalidPattern(_))));
}

#[tokio::test]
async fn ripgrep_resume_continues_the_ordered_walk() {
    // senpi#7252/#8031: a cursor skips the covered prefix while counts keep describing the whole walk.
    let directory = tempfile::tempdir().unwrap();
    let root = dunce::canonicalize(directory.path()).unwrap();
    std::fs::create_dir(root.join("b")).unwrap();
    for name in ["a.ts", "b/c.ts", "b.ts", "d.ts"] {
        std::fs::write(root.join(name), "needle\n").unwrap();
    }
    let request = GrepEngineRequest {
        pattern: "needle".into(),
        cwd: root.to_string_lossy().into_owned(),
        paths: vec![root.to_string_lossy().into_owned()],
        ..Default::default()
    };
    let first = rg_engine::search(
        GrepEngineRequest {
            max_count: Some(1),
            ..request.clone()
        },
        &AbortSignal::default(),
    )
    .await
    .unwrap();
    assert_eq!(
        (
            first.files_searched,
            first.files_total,
            first.resume_after.as_deref()
        ),
        (1, Some(4), Some("a.ts"))
    );
    let rest = rg_engine::search(
        GrepEngineRequest {
            resume_after: Some("a.ts".into()),
            ..request.clone()
        },
        &AbortSignal::default(),
    )
    .await
    .unwrap();
    assert_eq!(
        rest.matches
            .iter()
            .map(|row| row.path.as_str())
            .collect::<Vec<_>>(),
        ["b.ts", "b/c.ts", "d.ts"]
    );
    assert_eq!(
        (rest.files_searched, rest.files_total, rest.resume_after),
        (4, Some(4), None)
    );
    let past = rg_engine::search(
        GrepEngineRequest {
            resume_after: Some("z".into()),
            ..request
        },
        &AbortSignal::default(),
    )
    .await
    .unwrap();
    assert!(past.matches.is_empty());
    assert_eq!((past.files_searched, past.resume_after), (4, None));
}

#[tokio::test]
async fn ripgrep_searches_large_files_in_full() {
    // senpi#8025/#8039: a match past 4 MiB is found and a NUL past 4 MiB still marks the file binary.
    let directory = tempfile::tempdir().unwrap();
    let lines = 3 * 1024 * 1024;
    let mut large = b"needle\n".to_vec();
    large.extend_from_slice("x\n".repeat(lines).as_bytes());
    large.extend_from_slice(b"needle\n");
    std::fs::write(directory.path().join("big.txt"), &large).unwrap();
    large.extend_from_slice(b"\0\n");
    std::fs::write(directory.path().join("big-late-nul.txt"), &large).unwrap();
    let result = rg_engine::search(
        GrepEngineRequest {
            pattern: "needle".into(),
            cwd: directory.path().to_string_lossy().into_owned(),
            paths: vec![directory.path().to_string_lossy().into_owned()],
            ..Default::default()
        },
        &AbortSignal::default(),
    )
    .await
    .unwrap();
    assert_eq!(
        result
            .matches
            .iter()
            .map(|row| (row.path.as_str(), row.line))
            .collect::<Vec<_>>(),
        [
            ("big.txt", 1),
            ("big.txt", u32::try_from(lines).unwrap() + 2)
        ]
    );
    assert_eq!(result.skipped_binary, 1);
    assert_eq!(result.counts.files, 1);
}
