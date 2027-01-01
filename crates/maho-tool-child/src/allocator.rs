//! Process allocator for the `mhc` binary. glibc malloc keeps the free chunks left behind by
//! short-lived subagent sessions, so a multi-agent session's resident set ratchets upward even
//! after every subagent is dropped and `malloc_trim` runs. On unix the binary uses jemalloc with
//! immediate page return from one arena and single-page small-size slabs, so a slab pinned by one
//! surviving object holds 4 KiB instead of a multi-page run; Windows keeps the system heap.
#![allow(unsafe_code)]

#[cfg(unix)]
pub type MahoAllocator = tikv_jemallocator::Jemalloc;
#[cfg(unix)]
pub const ALLOCATOR: MahoAllocator = tikv_jemallocator::Jemalloc;

#[cfg(not(unix))]
pub type MahoAllocator = std::alloc::System;
#[cfg(not(unix))]
pub const ALLOCATOR: MahoAllocator = std::alloc::System;

/// Read by jemalloc at its first allocation; `_RJEM_MALLOC_CONF` in the environment still overrides it.
///
/// `retain:false` bounds the footprint of a long-lived session on macOS, and whether it buys
/// anything depends on how the OS accounts for a purged-but-retained page:
///
/// - macOS counts it. With jemalloc's default `retain:true` the purged pages stay in retained VM
///   areas and `phys_footprint` keeps the peak it ever reached, which showed up as hundreds of MB of
///   `App-Specific Tag 15` in a single session whose live heap was a few MB. Measured on one session
///   over six identical turns: 170 -> 106 MB footprint, 216 -> 98 MB RSS. A probe that freed 64 MiB
///   then purged kept 81 MB `retained` with the default and 0 MB with `retain:false`.
/// - Linux does not, so its config leaves `retain` at the default: measured on a 131 MiB session,
///   steady RSS was 452 MB both ways and `allocated` was 283 MB both ways, while only `retained`
///   address space moved, 1144 MB -> 0 MB. Turning the knob on there would cost a re-mmap whenever
///   the heap regrows and buy no resident memory.
///
/// `dirty_decay_ms:0`/`muzzy_decay_ms:0` on non-Linux unix release dirty and muzzy pages
/// immediately because Mach-O jemalloc has no background purge thread (a non-zero decay window
/// there could leave idle pages unpurged indefinitely until future allocations trigger decay).
/// One arena keeps the purge addressable as a single unit, the 4 KiB slabs mean a slab pinned by
/// one surviving object holds one page instead of a multi-page run, and `tcache_max:1024` bounds
/// the per-thread cache.
///
/// PERF-DIVERGENCE(allocator.rs Linux decay): upstream/original Linux config used
/// `dirty_decay_ms:0,muzzy_decay_ms:0`, which bypassed `background_thread:true` and forced
/// synchronous `madvise(MADV_DONTNEED)` + `futex` wakeups on every freed 4 KiB slab (~24k
/// `madvise` calls on startup, ~90k on a 1,000-turn RPC turn). Setting both Linux decay windows
/// to `100` ms keeps `background_thread:true`, `narenas:1`, `slab_sizes:1-4096:1`, and
/// `tcache_max:1024` intact: it cuts `madvise` ~42-50x, minor page faults ~4-11x, and
/// startup/turn wall time ~44-56% while returning idle dirty/muzzy pages (including multi-GB
/// image bursts) to the OS within ~1 s. Non-Linux unix keeps `0` and Windows keeps the system
/// heap.
#[cfg(target_os = "linux")]
pub const LINUX_DECAY_MS: isize = 100;

#[cfg(target_os = "linux")]
#[unsafe(export_name = "_rjem_malloc_conf")]
pub static JEMALLOC_CONF: &[u8; 107] =
    b"background_thread:true,dirty_decay_ms:100,muzzy_decay_ms:100,narenas:1,slab_sizes:1-4096:1,tcache_max:1024\0";
#[cfg(all(unix, not(target_os = "linux")))]
#[unsafe(export_name = "_rjem_malloc_conf")]
pub static JEMALLOC_CONF: &[u8; 93] =
    b"retain:false,dirty_decay_ms:0,muzzy_decay_ms:0,narenas:1,slab_sizes:1-4096:1,tcache_max:1024\0";

/// jemalloc's process-wide byte counters (`stats.*`), refreshed when read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HeapStats {
    /// Bytes handed out to the program.
    pub allocated: usize,
    /// Bytes in pages that hold at least one live allocation.
    pub active: usize,
    /// Bytes physically resident in pages the allocator maps.
    pub resident: usize,
    /// Bytes in active extents mapped by the allocator.
    pub mapped: usize,
    /// Bytes of address space kept for reuse but returned to the OS.
    pub retained: usize,
    /// Bytes of allocator bookkeeping.
    pub metadata: usize,
}

/// Current allocator counters; `None` where the process does not use jemalloc.
pub fn heap_stats() -> Option<HeapStats> {
    #[cfg(unix)]
    {
        fn read(name: &[u8]) -> Option<usize> {
            let mut value = 0usize;
            let mut len = std::mem::size_of::<usize>();
            // SAFETY: `name` is a NUL-terminated mallctl name for a `size_t` statistic, and
            // `value`/`len` describe a writable buffer of exactly that width.
            let status = unsafe {
                tikv_jemalloc_sys::mallctl(
                    name.as_ptr().cast(),
                    (&raw mut value).cast(),
                    &raw mut len,
                    std::ptr::null_mut(),
                    0,
                )
            };
            (status == 0).then_some(value)
        }
        let mut epoch = 1u64;
        let mut len = std::mem::size_of::<u64>();
        // SAFETY: `epoch` takes and returns a `uint64_t`; both buffers point at `epoch` with its
        // exact width. Writing it refreshes the cached `stats.*` counters read below.
        let status = unsafe {
            tikv_jemalloc_sys::mallctl(
                c"epoch".as_ptr(),
                (&raw mut epoch).cast(),
                &raw mut len,
                (&raw mut epoch).cast(),
                std::mem::size_of::<u64>(),
            )
        };
        if status != 0 {
            return None;
        }
        Some(HeapStats {
            allocated: read(b"stats.allocated\0")?,
            active: read(b"stats.active\0")?,
            resident: read(b"stats.resident\0")?,
            mapped: read(b"stats.mapped\0")?,
            retained: read(b"stats.retained\0")?,
            metadata: read(b"stats.metadata\0")?,
        })
    }
    #[cfg(not(unix))]
    {
        None
    }
}

/// Flush the calling thread's cache and purge every arena after a large release.
pub fn reclaim_unused_heap() {
    #[cfg(unix)]
    {
        const FLUSH_TCACHE: &[u8] = b"thread.tcache.flush\0";
        const PURGE_ALL_ARENAS: &[u8] = b"arena.4096.purge\0";
        for name in [FLUSH_TCACHE, PURGE_ALL_ARENAS] {
            // SAFETY: `name` is a NUL-terminated mallctl name for a void action that reads and
            // writes no value, so every pointer argument is null and the length is 0.
            unsafe {
                let _ = tikv_jemalloc_sys::mallctl(
                    name.as_ptr().cast(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    0,
                );
            }
        }
    }

    #[cfg(target_os = "windows")]
    {
        unsafe extern "C" {
            fn _heapmin() -> libc::c_int;
        }
        // SAFETY: `_heapmin` releases unused CRT heap segments to the OS.
        unsafe {
            let _ = _heapmin();
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[global_allocator]
    static TEST_ALLOCATOR: MahoAllocator = ALLOCATOR;

    fn option<T: Default>(name: &[u8]) -> T {
        let mut value = T::default();
        let mut len = std::mem::size_of::<T>();
        // SAFETY: `name` is NUL-terminated and names an option whose C type has the width of
        // `T`; `value` and `len` describe a writable buffer of that width.
        let status = unsafe {
            tikv_jemalloc_sys::mallctl(
                name.as_ptr().cast(),
                (&mut value as *mut T).cast(),
                &mut len,
                std::ptr::null_mut(),
                0,
            )
        };
        assert_eq!(status, 0, "mallctl {}", String::from_utf8_lossy(name));
        value
    }

    #[test]
    fn embedded_configuration_returns_pages_immediately_from_one_arena() {
        if std::env::var_os("_RJEM_MALLOC_CONF").is_some() {
            return;
        }
        #[cfg(target_os = "linux")]
        {
            assert_eq!(option::<isize>(b"opt.dirty_decay_ms\0"), LINUX_DECAY_MS);
            assert_eq!(option::<isize>(b"opt.muzzy_decay_ms\0"), LINUX_DECAY_MS);
            assert!(option::<bool>(b"opt.background_thread\0"));
        }
        #[cfg(not(target_os = "linux"))]
        {
            assert!(!option::<bool>(b"opt.retain\0"));
            assert_eq!(option::<isize>(b"opt.dirty_decay_ms\0"), 0);
            assert_eq!(option::<isize>(b"opt.muzzy_decay_ms\0"), 0);
        }
        assert_eq!(option::<u32>(b"opt.narenas\0"), 1);
        assert_eq!(option::<usize>(b"opt.tcache_max\0"), 1024);
    }

    #[test]
    fn heap_stats_track_a_live_allocation() {
        let before = heap_stats().expect("jemalloc stats");
        let block = vec![7u8; 8 << 20];
        let during = heap_stats().expect("jemalloc stats");
        assert!(
            during.allocated >= before.allocated + (8 << 20) - (1 << 20),
            "{before:?} -> {during:?}"
        );
        assert!(during.active >= during.allocated && during.resident >= during.active / 2);
        drop(block);
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn purged_pages_are_returned_instead_of_retained() {
        if std::env::var_os("_RJEM_MALLOC_CONF").is_some() {
            return;
        }
        let block = vec![9u8; 32 << 20];
        let grown = heap_stats().expect("jemalloc stats");
        assert!(grown.allocated >= 32 << 20, "{grown:?}");
        drop(block);
        reclaim_unused_heap();
        let after = heap_stats().expect("jemalloc stats");
        // With jemalloc's default `retain:true` these pages stay in retained VM areas, so the
        // process keeps ~32 MiB of address space and footprint after the allocation is gone.
        assert!(
            after.retained < 8 << 20,
            "retained {} bytes after a 32 MiB free (active {}, resident {})",
            after.retained,
            after.active,
            after.resident
        );
    }

    #[cfg(target_os = "linux")]
    fn resident_kb() -> usize {
        let status = std::fs::read_to_string("/proc/self/status").expect("proc status");
        status
            .lines()
            .find_map(|line| line.strip_prefix("RssAnon:"))
            .and_then(|value| value.trim().trim_end_matches("kB").trim().parse().ok())
            .expect("RssAnon")
    }

    /// The resident size once it is below `target`, or after 5 s.
    #[cfg(target_os = "linux")]
    fn resident_kb_below(target: usize) -> usize {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let resident = resident_kb();
            if resident < target || std::time::Instant::now() >= deadline {
                return resident;
            }
            std::thread::yield_now();
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn freed_transcript_strings_interleaved_with_small_survivors_return_to_the_os() {
        let before = resident_kb();
        let mut survivors: Vec<Box<[u8; 48]>> = Vec::with_capacity(32 * 1024);
        let mut transient: Vec<Vec<u8>> = Vec::with_capacity(32 * 1024);
        for index in 0..32 * 1024 {
            transient.push(vec![index as u8; 2048]);
            survivors.push(Box::new([index as u8; 48]));
        }
        let grown = resident_kb();
        assert!(grown >= before + 48 * 1024, "{before} -> {grown}");
        drop(transient);
        reclaim_unused_heap();
        // jemalloc skips an explicit purge while its background thread is purging the same arena,
        // so the pages can leave a moment later.
        let after = resident_kb_below(before + 16 * 1024);
        assert!(
            after < before + 16 * 1024,
            "RssAnon stayed at {after} kB with {} small survivors (was {before}, peak {grown})",
            survivors.len()
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn background_thread_decays_freed_pages_without_manual_reclaim() {
        if std::env::var_os("_RJEM_MALLOC_CONF").is_some() {
            return;
        }
        reclaim_unused_heap();
        let before = resident_kb();
        let mut transient: Vec<Vec<u8>> = Vec::with_capacity(32 * 1024);
        for index in 0..32 * 1024 {
            transient.push(vec![index as u8; 2048]);
        }
        let grown = resident_kb();
        assert!(grown >= before + 48 * 1024, "{before} -> {grown}");
        drop(transient);

        let after = resident_kb_below(before + 16 * 1024);
        assert!(
            after < before + 16 * 1024,
            "background thread did not decay freed pages within 5s: RssAnon stayed at {after} kB (was {before}, peak {grown})"
        );
    }

    #[cfg(target_os = "linux")]
    fn set_arena0_decay_ms(decay_ms: isize) -> (isize, isize) {
        let mut prev_dirty = 0isize;
        let mut prev_muzzy = 0isize;
        let mut len = std::mem::size_of::<isize>();
        let mut next = decay_ms;
        // SAFETY: `arena.0.{dirty,muzzy}_decay_ms` take and return a `ssize_t` (`isize`).
        unsafe {
            let s1 = tikv_jemalloc_sys::mallctl(
                c"arena.0.dirty_decay_ms".as_ptr(),
                (&raw mut prev_dirty).cast(),
                &raw mut len,
                (&raw mut next).cast(),
                std::mem::size_of::<isize>(),
            );
            assert_eq!(s1, 0, "mallctl arena.0.dirty_decay_ms");
            len = std::mem::size_of::<isize>();
            let s2 = tikv_jemalloc_sys::mallctl(
                c"arena.0.muzzy_decay_ms".as_ptr(),
                (&raw mut prev_muzzy).cast(),
                &raw mut len,
                (&raw mut next).cast(),
                std::mem::size_of::<isize>(),
            );
            assert_eq!(s2, 0, "mallctl arena.0.muzzy_decay_ms");
        }
        (prev_dirty, prev_muzzy)
    }

    #[cfg(target_os = "linux")]
    struct Arena0DecayGuard {
        prev_dirty: isize,
        prev_muzzy: isize,
    }

    #[cfg(target_os = "linux")]
    impl Arena0DecayGuard {
        fn new(decay_ms: isize) -> Self {
            let (prev_dirty, prev_muzzy) = set_arena0_decay_ms(decay_ms);
            Self {
                prev_dirty,
                prev_muzzy,
            }
        }
    }

    #[cfg(target_os = "linux")]
    impl Drop for Arena0DecayGuard {
        fn drop(&mut self) {
            let mut dirty = self.prev_dirty;
            let mut muzzy = self.prev_muzzy;
            // SAFETY: restores the previous `ssize_t` (`isize`) arena decay timers.
            unsafe {
                let _ = tikv_jemalloc_sys::mallctl(
                    c"arena.0.dirty_decay_ms".as_ptr(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    (&raw mut dirty).cast(),
                    std::mem::size_of::<isize>(),
                );
                let _ = tikv_jemalloc_sys::mallctl(
                    c"arena.0.muzzy_decay_ms".as_ptr(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    (&raw mut muzzy).cast(),
                    std::mem::size_of::<isize>(),
                );
            }
        }
    }

    #[cfg(target_os = "linux")]
    fn minor_page_faults() -> i64 {
        let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
        // SAFETY: `RUSAGE_SELF` writes into the initialized `rusage` struct.
        let status = unsafe { libc::getrusage(libc::RUSAGE_SELF, &raw mut usage) };
        assert_eq!(status, 0, "getrusage");
        usage.ru_minflt
    }

    #[cfg(target_os = "linux")]
    fn churn_transient_slabs(decay_ms: isize) -> (std::time::Duration, i64) {
        let _guard = Arena0DecayGuard::new(decay_ms);
        reclaim_unused_heap();
        let faults_before = minor_page_faults();
        let start = std::time::Instant::now();
        let mut checksum = 0usize;
        for round in 0..8usize {
            let mut batch: Vec<Vec<u8>> = Vec::with_capacity(2048);
            for idx in 0..2048usize {
                let mut buf = vec![(round.wrapping_add(idx)) as u8; 2048];
                checksum = checksum.wrapping_add(usize::from(buf[0]));
                buf[2047] = checksum as u8;
                batch.push(buf);
            }
            std::hint::black_box(&batch);
            drop(batch);
        }
        std::hint::black_box(checksum);
        let elapsed = start.elapsed();
        let faults = minor_page_faults().saturating_sub(faults_before);
        (elapsed, faults)
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn benchmark_decay_zero_vs_configured_in_one_run() {
        const LEGACY_IMMEDIATE_DECAY_MS: isize = 0;
        if std::env::var_os("_RJEM_MALLOC_CONF").is_some() {
            return;
        }
        let mut before_times = Vec::new();
        let mut after_times = Vec::new();
        let mut before_faults = Vec::new();
        let mut after_faults = Vec::new();
        for round in 0..5 {
            if round % 2 == 0 {
                let (t0, f0) = churn_transient_slabs(LEGACY_IMMEDIATE_DECAY_MS);
                let (t1, f1) = churn_transient_slabs(LINUX_DECAY_MS);
                before_times.push(t0);
                before_faults.push(f0);
                after_times.push(t1);
                after_faults.push(f1);
            } else {
                let (t1, f1) = churn_transient_slabs(LINUX_DECAY_MS);
                let (t0, f0) = churn_transient_slabs(LEGACY_IMMEDIATE_DECAY_MS);
                before_times.push(t0);
                before_faults.push(f0);
                after_times.push(t1);
                after_faults.push(f1);
            }
        }
        before_times.sort();
        after_times.sort();
        before_faults.sort();
        after_faults.sort();
        let med_before_ms = before_times[2].as_secs_f64() * 1000.0;
        let med_after_ms = after_times[2].as_secs_f64() * 1000.0;
        let med_before_flt = before_faults[2];
        let med_after_flt = after_faults[2];
        eprintln!(
            "allocator decay benchmark: decay=0ms {med_before_ms:.2}ms ({med_before_flt} minflt) vs decay={LINUX_DECAY_MS}ms {med_after_ms:.2}ms ({med_after_flt} minflt)"
        );
        assert!(
            med_after_flt * 2 < med_before_flt,
            "expected decay={LINUX_DECAY_MS}ms ({med_after_flt} minflt) to incur less than half the minor page faults of decay=0ms ({med_before_flt} minflt)"
        );
    }
}
