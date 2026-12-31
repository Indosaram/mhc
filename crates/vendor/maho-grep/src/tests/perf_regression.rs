use super::corpus::Corpus;
use crate::test_stats;
use std::sync::atomic::Ordering;
use std::sync::Mutex;

// Serialize tests that inspect global test_stats counters.
static STATS_LOCK: Mutex<()> = Mutex::new(());

#[test]
fn single_pass_read_no_double_scan() {
    let _guard = STATS_LOCK.lock().unwrap();
    let c = Corpus::new();
    let payload = "no match on this line\n".repeat(12_000); // ~264 KiB
    let payload_len = payload.len();
    c.put("large.txt", payload);

    test_stats::reset();
    let r = c.search(&c.options());
    assert!(r.matches.is_empty());
    let read_bytes = test_stats::READ_BYTES.load(Ordering::Relaxed);
    assert!(
        read_bytes <= payload_len,
        "expected single-pass read (<= {payload_len} bytes), got {read_bytes} bytes"
    );
}

#[test]
fn avoids_per_file_searcher_walk_lock_and_101_barriers() {
    let _guard = STATS_LOCK.lock().unwrap();
    let c = Corpus::new();
    for i in 0..1_500 {
        c.put(&format!("dir_{:02}/file_{:04}.rs", i / 100, i), "fn foo() {}\n");
    }
    let mut o = c.options();
    o.max_count = Some(100);
    o.pattern = "RARE_NEEDLE_NOT_PRESENT".into();

    test_stats::reset();
    // One thread: with more, work stealing decides how often a new worker state is built.
    let pool = rayon::ThreadPoolBuilder::new().num_threads(1).build().unwrap();
    let r = pool.install(|| c.search(&o));
    assert!(r.matches.is_empty());
    assert_eq!(r.files_searched, 1_500);

    let searcher_builds = test_stats::SEARCHER_BUILDS.load(Ordering::Relaxed);
    let barriers = test_stats::CHUNK_BARRIERS.load(Ordering::Relaxed);
    let walk_locks = test_stats::WALK_LOCK_ACQUISITIONS.load(Ordering::Relaxed);

    assert!(
        barriers <= 6,
        "expected adaptive chunking (<= 6 barriers for 1500 files), got {barriers}"
    );
    assert!(
        searcher_builds <= 16,
        "expected reused Searcher per worker (<= 16 builds), got {searcher_builds}"
    );
    assert!(
        walk_locks <= 64,
        "expected per-thread walk batching (<= 64 lock acquisitions), got {walk_locks}"
    );
}
