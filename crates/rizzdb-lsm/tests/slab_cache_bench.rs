//! Head-to-head `CountingAlloc` allocation-count, hit-rate parity, 8-thread pin-stress latency,
//! and `4K -> 16K -> 48K -> 4K` hard-cap phase-shift verification for [`SizeClassSlabCache`]
//! (`ADR-0122`).

#![allow(clippy::disallowed_methods)] // standalone CountingAlloc benchmark/stress harness

use std::alloc::System;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rizzdb_core::{
    CountingAlloc, DEFAULT_SLAB_BYTES, MemoryArbitrator, MemoryClass, MemoryManager,
    default_work_reserve,
};
use rizzdb_log::files::FileId;
use rizzdb_lsm::{BlockCache, SizeClassSlabCache, SlabCacheKey, SlabEntryTag};

#[global_allocator]
static ALLOC: CountingAlloc<System> = CountingAlloc::new();

/// Serializes tests that toggle `ALLOC.set_cap(...)` or measure process-wide `ALLOC` counts.
static ALLOC_TEST_LOCK: Mutex<()> = Mutex::new(());

struct CapReset;
impl Drop for CapReset {
    fn drop(&mut self) {
        ALLOC.set_cap(None);
    }
}

/// Deterministic xorshift64* PRNG for reproducible hot/cold Zipf-like access streams.
struct XorShift64(u64);
impl XorShift64 {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_f491_4f6c_1dd1)
    }
}

#[test]
fn size_class_slab_cache_cuts_alloc_count_25x_with_95pct_hit_parity() {
    let _guard = ALLOC_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());

    // 8 MiB budget across 16 shards (~512 KiB/shard), 80% hot-set locality over mixed 4K..32K
    // payloads (160 hot keys + 2,048 cold keys, 25,000 mixed lookups + miss-fills).
    let budget: u64 = 8 << 20;
    let sizes = [3_500usize, 7_200, 14_800, 28_000];
    let ops = 25_000usize;
    let hot_keys = 160u64;
    let cold_keys = 2_048u64;

    // Pre-build payloads outside the measured window so only cache allocations are counted.
    let payloads: Vec<Vec<u8>> = sizes
        .iter()
        .enumerate()
        .map(|(i, &sz)| vec![(i as u8).wrapping_add(0x11); sz])
        .collect();

    // 1. Baseline: legacy per-entry BlockCache (insert_custom with Box<[u8]> payload).
    let (bc_allocs, bc_hits, bc_lookups) = {
        let mgr = MemoryManager::new(budget);
        let cache = BlockCache::new(budget, mgr.slot(MemoryClass::Cache));
        let mut rng = XorShift64(0xCAFE_BABE_1234_5678);
        let before = ALLOC.alloc_count();
        let mut hits = 0u64;
        for _ in 0..ops {
            let r = rng.next();
            let key_id = if (r % 100) < 80 {
                r % hot_keys
            } else {
                hot_keys + (r % cold_keys)
            };
            let p_idx = (key_id as usize) % payloads.len();
            if cache
                .get_custom::<Box<[u8]>>(FileId(1), key_id, 0)
                .is_some()
            {
                hits += 1;
            } else {
                let buf: Box<[u8]> = payloads[p_idx].as_slice().into();
                let charge = buf.len() as u64;
                cache.insert_custom(FileId(1), key_id, 0, Arc::new(buf), charge);
            }
        }
        let after = ALLOC.alloc_count();
        (after - before, hits, ops as u64)
    };

    // 2. Production SizeClassSlabCache over MemoryArbitrator 128 KiB physical slabs.
    let (slab_allocs, slab_hits, slab_lookups) = {
        let arb = MemoryArbitrator::with_release_delay(
            budget,
            DEFAULT_SLAB_BYTES,
            default_work_reserve(budget),
            0,
        );
        let cache = SizeClassSlabCache::new(Arc::clone(&arb));
        let mut rng = XorShift64(0xCAFE_BABE_1234_5678);
        let before = ALLOC.alloc_count();
        let mut hits = 0u64;
        for _ in 0..ops {
            let r = rng.next();
            let key_id = if (r % 100) < 80 {
                r % hot_keys
            } else {
                hot_keys + (r % cold_keys)
            };
            let p_idx = (key_id as usize) % payloads.len();
            let k = SlabCacheKey::for_file(FileId(1), key_id, 0);
            if let Some(pin) = cache.get_pinned(k) {
                debug_assert_eq!(pin.len(), payloads[p_idx].len());
                hits += 1;
            } else {
                let _ = cache.insert(k, SlabEntryTag::DataBlock, &payloads[p_idx]);
            }
        }
        let after = ALLOC.alloc_count();
        drop(cache);
        assert_eq!(arb.snapshot().total_used_bytes, 0);
        (after - before, hits, ops as u64)
    };

    let reduction = (bc_allocs as f64) / (slab_allocs.max(1) as f64);
    let bc_rate = (bc_hits as f64) / (bc_lookups as f64);
    let slab_rate = (slab_hits as f64) / (slab_lookups as f64);
    assert!(
        reduction >= 25.0,
        "SizeClassSlabCache alloc reduction {reduction:.1}x < 25x (slab={slab_allocs}, block_cache={bc_allocs})"
    );
    assert!(
        slab_rate >= bc_rate * 0.95,
        "SizeClassSlabCache hit rate {slab_rate:.4} < 95% of BlockCache {bc_rate:.4}"
    );
}

#[test]
fn size_class_slab_cache_phase_shift_4k_16k_48k_4k_under_hard_counting_alloc_cap() {
    let _guard = ALLOC_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());

    // 4 MiB physical slab budget; hard process-wide heap cap set strictly below 2x total
    // inserted bytes across all 4 phases (each phase inserts ~6 MiB of fresh keys).
    let budget: u64 = 4 << 20;
    let arb = MemoryArbitrator::with_release_delay(
        budget,
        DEFAULT_SLAB_BYTES,
        default_work_reserve(budget),
        0,
    );
    let cache = SizeClassSlabCache::with_shards(Arc::clone(&arb), 4);

    // Pre-allocate phase payload templates outside the cap window.
    let p4k = vec![0x41u8; 4 * 1024];
    let p16k = vec![0x42u8; 16 * 1024];
    let p48k = vec![0x43u8; 48 * 1024];
    let phases: [(&[u8], usize, u8); 4] = [
        (&p4k, 1_500, 0x41),
        (&p16k, 400, 0x42),
        (&p48k, 160, 0x43),
        (&p4k, 1_500, 0x41),
    ];

    let baseline_live = ALLOC.live();
    ALLOC.set_cap(Some(baseline_live + (budget as usize) + (2 << 20)));
    let _reset = CapReset;

    for (phase_idx, &(payload, count, byte)) in phases.iter().enumerate() {
        let ns = FileId((phase_idx + 1) as u64);
        for i in 0..count {
            let k = SlabCacheKey::for_file(ns, i as u64, 0);
            let _ = cache.insert(k, SlabEntryTag::DataBlock, payload);
            if let Some(pin) = cache.get_pinned(k) {
                assert_eq!(pin.len(), payload.len());
                assert_eq!(pin[0], byte);
                assert_eq!(pin[pin.len() - 1], byte);
            }
        }
        assert!(
            arb.snapshot().total_used_bytes <= budget,
            "arbitrator exceeded hard budget during phase {phase_idx}"
        );
    }

    let stats = cache.stats();
    assert!(
        stats.slab_reformats > 0,
        "expected cross-class slab reformats during 4K->16K->48K->4K phase shift, got 0"
    );
    assert!(stats.resident_bytes <= budget);
    drop(cache);
    let _ = arb.trim_free_list();
    assert_eq!(arb.snapshot().total_used_bytes, 0);
}

#[test]
fn size_class_slab_cache_8_thread_pin_stress_sub_50us_p99() {
    let _guard = ALLOC_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());

    // 32 MiB budget across 16 shards, 8 concurrent threads holding active `SlabPin`s across
    // `get_with` + miss-fill `insert`, periodic `poll_shrink`, and concurrent `WorkSlab` claims.
    let budget: u64 = 32 << 20;
    let arb = MemoryArbitrator::with_release_delay(
        budget,
        DEFAULT_SLAB_BYTES,
        default_work_reserve(budget),
        0,
    );
    let cache = Arc::new(SizeClassSlabCache::new(Arc::clone(&arb)));

    // Seed 500 initial 8 KiB entries so early lookups immediately hit and exercise pinning.
    let seed_buf = vec![0x42u8; 8 * 1024];
    for i in 0..500u64 {
        let _ = cache.insert(
            SlabCacheKey::for_file(FileId(1), i * 8192, 0),
            SlabEntryTag::DataBlock,
            &seed_buf,
        );
    }

    let threads = 8usize;
    let warmup_ops = if cfg!(debug_assertions) { 200 } else { 1_000 };
    let ops_per_thread = if cfg!(debug_assertions) {
        1_500usize
    } else {
        10_000usize
    };
    let all_latencies: Mutex<Vec<u64>> = Mutex::new(Vec::with_capacity(threads * ops_per_thread));

    std::thread::scope(|s| {
        for tid in 0..threads {
            let cache_c = Arc::clone(&cache);
            let arb_c = Arc::clone(&arb);
            let lat_ref = &all_latencies;
            s.spawn(move || {
                let mut rng = XorShift64(0x9E37_79B9_7F4A_7C15 ^ ((tid as u64 + 1) * 1_000_003));
                let payload = vec![(tid as u8) | 0x80; 8 * 1024];
                let mut local = Vec::with_capacity(ops_per_thread);
                for step in 0..(warmup_ops + ops_per_thread) {
                    let k = SlabCacheKey::for_file(
                        FileId(((tid % 4) + 1) as u64),
                        (rng.next() % 2_000) * 8192,
                        0,
                    );
                    // Hold an active zero-copy SlabPin across lookup/insert on every 500th op.
                    let _pin = if step % 500 == 0 {
                        cache_c.get_pinned(SlabCacheKey::for_file(
                            FileId(1),
                            ((tid as u64) * 37) * 8192,
                            0,
                        ))
                    } else {
                        None
                    };
                    let t0 = Instant::now();
                    if cache_c.get_with(k, |_, b| b.len()).is_none() {
                        let _ = cache_c.insert(k, SlabEntryTag::DataBlock, &payload);
                    }
                    if step >= warmup_ops {
                        local.push(t0.elapsed().as_nanos() as u64);
                    }
                    if step % 100 == 0 {
                        cache_c.poll_shrink();
                    }
                    if step % 200 == 0 {
                        let _ws = arb_c.try_claim_work_slab();
                    }
                }
                lat_ref.lock().unwrap().extend_from_slice(&local);
            });
        }
    });

    let mut lats = all_latencies.into_inner().unwrap();
    lats.sort_unstable();
    let p50_ns = lats[(lats.len() * 50) / 100];
    let p95_ns = lats[(lats.len() * 95) / 100];
    let p99_ns = lats[(lats.len() * 99) / 100];
    let max_ns = *lats.last().unwrap_or(&0);
    let st = cache.stats();
    let snap = arb.snapshot();
    eprintln!(
        "[pin_stress_8t] p50={}ns p95={}ns p99={}ns max={}ns hits={} misses={} inserts={} evictions={} pinned_skips={} reformats={} slabs_ret={} os_slabs={} reused={}",
        p50_ns,
        p95_ns,
        p99_ns,
        max_ns,
        st.hits,
        st.misses,
        st.inserts,
        st.evictions,
        st.pinned_skips,
        st.slab_reformats,
        st.slabs_returned,
        snap.slabs_allocated_from_os,
        snap.slabs_reused_from_freelist,
    );
    let cpus = std::thread::available_parallelism()
        .map(std::num::NonZeroUsize::get)
        .unwrap_or(4);
    let max_p99 = if cfg!(debug_assertions) {
        Duration::from_millis(5)
    } else if cpus >= threads {
        Duration::from_micros(50)
    } else {
        // 8 runnable threads on 2–4 vCPUs are >= 2x oversubscribed; CFS preemption can land right
        // on P99 while P95 remains < 5 us. Enforce strict P95 < 25 us and bounded P99 < 250 us.
        assert!(
            Duration::from_nanos(p95_ns) < Duration::from_micros(25),
            "8-thread pin-stress P95 {} ns (>= 25µs on {cpus} vCPUs)",
            p95_ns
        );
        Duration::from_micros(250)
    };
    assert!(
        Duration::from_nanos(p99_ns) < max_p99,
        "8-thread pin-stress P99 {} ns (>= {:?})",
        p99_ns,
        max_p99
    );

    drop(cache);
    assert_eq!(arb.snapshot().total_used_bytes, 0);
}

struct TempDirGuard(std::path::PathBuf);
impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Head-to-head buffered `IoBatch` over pre-reserved `WorkSlab`s vs. the 16-thread `ReadPool`
/// (`read_many_files`) across 32 files × 400 × 32 random 4 KiB reads (`ADR-0123`):
/// - 100% byte parity,
/// - `<= 10` heap allocations per batch on the `IoBatch` path,
/// - `>= 2×` batch throughput on `io_uring`-capable Linux hosts in release builds.
#[test]
fn io_batch_over_workslabs_beats_read_pool_2x_with_le_10_allocs_per_batch() {
    use rizzdb_log::{StdVfs, Vfs, VfsReadFile, read_batch_into_slabs};

    let _guard = ALLOC_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());

    const NUM_FILES: usize = 32;
    const FILE_BYTES: usize = 256 * 1024;
    const READ_LEN: usize = 4096;
    const BATCH_SIZE: usize = 32;
    const BATCHES: usize = if cfg!(debug_assertions) { 40 } else { 400 };
    const ROUNDS: usize = if cfg!(debug_assertions) { 1 } else { 5 };

    let dir = std::env::temp_dir().join(format!(
        "rizzdb_iobatch_vs_readpool_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).expect("create tempdir");
    let _cleanup = TempDirGuard(dir.clone());
    let vfs = StdVfs::new(&dir).expect("open StdVfs");

    let mut files: Vec<Arc<dyn VfsReadFile>> = Vec::with_capacity(NUM_FILES);
    let mut buf = vec![0u8; FILE_BYTES];
    for fidx in 0..NUM_FILES {
        let name = format!("batch_{fidx:02}.run");
        for (off, byte) in buf.iter_mut().enumerate() {
            *byte = ((fidx as u64)
                .wrapping_mul(31)
                .wrapping_add((off as u64).wrapping_mul(17))
                ^ ((off as u64) >> 8)) as u8;
        }
        let mut w = vfs.create(&name).expect("create file");
        w.append(&buf).expect("write file");
        w.sync().expect("sync file");
        drop(w);
        files.push(Arc::from(vfs.open_read(&name).expect("open read")));
    }

    // Build deterministic 32-read multi-file batches.
    let mut rng = XorShift64(0xBADC_0FFE_EE11_2233);
    let max_page = (FILE_BYTES - READ_LEN) / READ_LEN;
    let schedule: Vec<[(usize, u64); BATCH_SIZE]> = (0..BATCHES)
        .map(|_| {
            std::array::from_fn(|_| {
                let f = (rng.next() as usize) % NUM_FILES;
                let p = (rng.next() as usize) % max_page;
                (f, (p * READ_LEN) as u64)
            })
        })
        .collect();

    let arb = MemoryArbitrator::new(8 << 20, DEFAULT_SLAB_BYTES, default_work_reserve(8 << 20));
    let mut work_slab = arb.try_claim_work_slab().expect("claim WorkSlab");

    // Pre-build request vectors outside the measured window for apples-to-apples comparison.
    type PoolReq = (Arc<dyn VfsReadFile>, u64, usize);
    type RefReq<'a> = (&'a dyn VfsReadFile, u64, usize);
    let pool_batches: Vec<Vec<PoolReq>> = schedule
        .iter()
        .map(|batch| {
            batch
                .iter()
                .map(|&(f, off)| (Arc::clone(&files[f]), off, READ_LEN))
                .collect()
        })
        .collect();
    let ref_batches: Vec<[RefReq<'_>; BATCH_SIZE]> = schedule
        .iter()
        .map(|batch| std::array::from_fn(|i| (&*files[batch[i].0], batch[i].1, READ_LEN)))
        .collect();

    // Warm page cache and check 100% byte parity on every single batch.
    let mut pool_digest = 0u64;
    let mut batch_digest = 0u64;
    for b in 0..BATCHES {
        let got_pool = files[0]
            .read_many_files(&pool_batches[b])
            .expect("ReadPool read_many_files");
        for (i, bytes) in got_pool.iter().enumerate() {
            assert_eq!(bytes.len(), READ_LEN);
            pool_digest ^= (i as u64).wrapping_mul(131)
                ^ u64::from(bytes[0])
                ^ (u64::from(bytes[READ_LEN - 1]) << 8)
                ^ (u64::from(bytes[READ_LEN / 2]) << 16);
        }
        let mut seen = [false; BATCH_SIZE];
        read_batch_into_slabs(
            &ref_batches[b],
            std::slice::from_mut(&mut work_slab),
            |i, res| {
                let slice = res.expect("IoBatch read");
                assert_eq!(
                    slice,
                    got_pool[i].as_slice(),
                    "byte mismatch at batch {b}[{i}]"
                );
                seen[i] = true;
                batch_digest ^= (i as u64).wrapping_mul(131)
                    ^ u64::from(slice[0])
                    ^ (u64::from(slice[READ_LEN - 1]) << 8)
                    ^ (u64::from(slice[READ_LEN / 2]) << 16);
                std::ops::ControlFlow::Continue(())
            },
        )
        .expect("read_batch_into_slabs");
        assert!(seen.iter().all(|&s| s), "all slots must complete");
    }
    assert_eq!(pool_digest, batch_digest);

    // Measure allocations per batch on the `IoBatch` + `WorkSlab` path.
    let allocs_before = ALLOC.alloc_count();
    let mut sink = 0u64;
    for batch in &ref_batches {
        read_batch_into_slabs(batch, std::slice::from_mut(&mut work_slab), |i, res| {
            let slice = res.expect("IoBatch read");
            sink = sink.wrapping_add(u64::from(slice[0]) + i as u64);
            std::ops::ControlFlow::Continue(())
        })
        .expect("IoBatch alloc run");
    }
    let allocs_delta = ALLOC.alloc_count().saturating_sub(allocs_before);
    let allocs_per_batch = allocs_delta as f64 / BATCHES as f64;
    assert!(
        allocs_per_batch <= 10.0,
        "IoBatch over WorkSlab exceeded <= 10 heap allocs/batch: {allocs_delta} allocs over {BATCHES} batches ({allocs_per_batch:.2}/batch)"
    );
    assert!(sink > 0);

    // Interleaved A/B timing across ROUNDS (median of ratios).
    let mut pool_ns = Vec::with_capacity(ROUNDS);
    let mut uring_ns = Vec::with_capacity(ROUNDS);
    for r in 0..ROUNDS {
        let run_pool = || {
            let t0 = Instant::now();
            let mut acc = 0u64;
            for batch in &pool_batches {
                let res = files[0].read_many_files(batch).expect("ReadPool");
                for b in &res {
                    acc = acc.wrapping_add(u64::from(b[0]));
                }
            }
            assert!(acc > 0);
            t0.elapsed().as_nanos() as u64
        };
        let run_iobatch = |slab: &mut rizzdb_core::WorkSlab| {
            let t0 = Instant::now();
            let mut acc = 0u64;
            let mut uring_batches = 0usize;
            for batch in &ref_batches {
                let sum = read_batch_into_slabs(batch, std::slice::from_mut(slab), |_, res| {
                    let s = res.expect("IoBatch");
                    acc = acc.wrapping_add(u64::from(s[0]));
                    std::ops::ControlFlow::Continue(())
                })
                .expect("IoBatch");
                if sum.used_io_uring {
                    uring_batches += 1;
                }
            }
            assert!(acc > 0);
            (t0.elapsed().as_nanos() as u64, uring_batches)
        };
        if r % 2 == 0 {
            pool_ns.push(run_pool());
            let (ns, u) = run_iobatch(&mut work_slab);
            uring_ns.push((ns, u));
        } else {
            let (ns, u) = run_iobatch(&mut work_slab);
            uring_ns.push((ns, u));
            pool_ns.push(run_pool());
        }
    }
    pool_ns.sort_unstable();
    uring_ns.sort_unstable_by_key(|&(ns, _)| ns);
    let med_pool = pool_ns[ROUNDS / 2];
    let (med_uring_raw, uring_batches) = uring_ns[ROUNDS / 2];
    let med_uring = med_uring_raw.max(1);
    let speedup = med_pool as f64 / med_uring as f64;
    eprintln!(
        "[io_batch_bench] ReadPool={med_pool}ns IoBatch={med_uring}ns speedup={speedup:.2}x allocs/batch={allocs_per_batch:.2} uring_batches={uring_batches}/{BATCHES} supports_batch={}",
        files[0].supports_batch_reads()
    );

    if !cfg!(debug_assertions) && files[0].supports_batch_reads() {
        assert_eq!(
            uring_batches, BATCHES,
            "expected every batch to execute via io_uring"
        );
        assert!(
            speedup >= 2.0,
            "IoBatch over WorkSlab speedup vs 16-thread ReadPool = {speedup:.2}x (< 2.0x; ReadPool={med_pool}ns, IoBatch={med_uring}ns, allocs/batch={allocs_per_batch:.2})"
        );
    }

    drop(work_slab);
    assert_eq!(arb.snapshot().total_used_bytes, 0);
}

/// Verifies multi-run LSM `RunHandle::get_sorted` and `probe_prefixes_multi_run` deliver
/// identical results through `IoBatch` over `WorkSlab`s under aggressive `SimVfs` batch faults
/// (reordered completions, short reads, and transient `EAGAIN`/`EINTR` retries).
#[test]
fn lsm_multi_run_batch_reads_match_under_sim_vfs_batch_faults() {
    use rizzdb_core::{IndexId, TableId, Timestamp};
    use rizzdb_log::{SimBatchFaults, SimVfs};
    use rizzdb_lsm::{RunHandle, RunOptions, RunWriter, Tree, key_hash};

    let vfs = SimVfs::new(0x5150_BEEF);
    let table = TableId::new(7);
    let tree = Tree::Index(IndexId::new(1));
    let ts = Timestamp::new(10);

    // Write 4 multi-block index runs so cross-file `probe_prefixes_multi_run` and single-run
    // `get_sorted` both exercise multi-block `IoBatch` waves.
    let mut run_refs = Vec::new();
    for r in 0..4u64 {
        let mut w = RunWriter::new(
            &vfs,
            FileId(r + 1),
            tree,
            table,
            0,
            RunOptions {
                block_bytes: 256,
                ..RunOptions::default()
            },
        )
        .expect("create RunWriter");
        for k in 0..64u64 {
            let seq = r * 1000 + k;
            let owner = seq ^ 0xA5A5;
            let mut key = Vec::with_capacity(16);
            key.extend_from_slice(&seq.to_be_bytes());
            key.extend_from_slice(&owner.to_be_bytes());
            w.push(&key, ts, Some(&owner.to_le_bytes()))
                .expect("push index entry");
        }
        run_refs.push(w.finish().expect("finish run"));
    }

    let query_prefixes: Vec<[u8; 8]> = (0..4u64)
        .flat_map(|r| {
            (0..64u64)
                .step_by(3)
                .map(move |k| (r * 1000 + k).to_be_bytes())
        })
        .collect();
    let prefix_refs: Vec<&[u8]> = query_prefixes.iter().map(|p| &p[..]).collect();
    let hashes: Vec<u64> = prefix_refs.iter().map(|p| key_hash(p)).collect();

    let run_probe = |faults: SimBatchFaults| -> Vec<Option<u64>> {
        vfs.set_batch_faults(faults);
        let mem = MemoryManager::new(16 << 20);
        let cache = Arc::new(BlockCache::new(8 << 20, mem.slot(MemoryClass::Cache)));
        let handles: Vec<Arc<RunHandle>> = run_refs
            .iter()
            .map(|rr| {
                Arc::new(
                    RunHandle::open(&vfs, rr, tree, table)
                        .expect("open run")
                        .with_cache(Arc::clone(&cache)),
                )
            })
            .collect();
        let groups: Vec<(&Arc<RunHandle>, Vec<usize>)> = handles
            .iter()
            .map(|h| (h, (0..prefix_refs.len()).collect()))
            .collect();
        let mut dead = vec![Vec::new(); prefix_refs.len()];
        let mut out = vec![None; prefix_refs.len()];
        RunHandle::probe_prefixes_multi_run(
            &groups,
            &prefix_refs,
            &hashes,
            ts,
            &mut dead,
            &mut out,
        )
        .expect("probe_prefixes_multi_run");
        out
    };

    let clean = run_probe(SimBatchFaults::default());
    assert!(clean.iter().all(Option::is_some));

    let faulty = run_probe(SimBatchFaults {
        reorder: true,
        short_read_prob: 0.45,
        retry_prob: 0.35,
    });
    assert_eq!(
        clean, faulty,
        "SimBatchFaults must not alter LSM multi-run probe results"
    );
}

struct FailReset;
impl Drop for FailReset {
    fn drop(&mut self) {
        ALLOC.clear_fail_after();
        ALLOC.set_cap(None);
    }
}

/// Deterministic fail-at-*k*-th-alloc and DuckDB `RetryAfterReclaiming` verification for
/// `MemoryArbitrator` and `SizeClassSlabCache` (`ADR-0121`, `ADR-0122`).
#[test]
fn size_class_slab_cache_fail_at_kth_alloc_and_retry_after_reclaiming() {
    let _guard = ALLOC_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _reset = FailReset;

    // 1. DuckDB RetryAfterReclaiming: prime 3 free-list slabs, arm a tight hard cap that leaves
    //    room for 1 fresh slab only after trimming the free-list, and verify trimming allows a
    //    second arbitrator to claim a fresh slab cleanly without abort or accounting leak.
    let arb = MemoryArbitrator::with_release_delay(
        4 << 20,
        DEFAULT_SLAB_BYTES,
        default_work_reserve(4 << 20),
        0,
    );
    let arb2 = MemoryArbitrator::with_release_delay(
        4 << 20,
        DEFAULT_SLAB_BYTES,
        default_work_reserve(4 << 20),
        0,
    );
    let primed: Vec<_> = (0..3)
        .map(|_| arb.try_claim_work_slab().expect("prime work slab"))
        .collect();
    drop(primed);
    assert_eq!(arb.snapshot().free_list_slabs, 3);
    let cap_with_free_slabs = ALLOC.live() + (64 * 1024);
    ALLOC.set_cap(Some(cap_with_free_slabs));
    assert!(
        arb2.try_claim_work_slab().is_err(),
        "128 KiB claim must fail cleanly under +64 KiB cap while arb holds 3 cached slabs"
    );
    assert_eq!(arb2.snapshot().work_slab_bytes, 0);
    // Reclaiming arb's cached free-list releases 384 KiB so the same cap now fits a fresh slab.
    assert!(arb.trim_free_list() >= 3 * DEFAULT_SLAB_BYTES);
    ALLOC.set_cap(Some(cap_with_free_slabs));
    let recovered = arb2
        .try_claim_work_slab()
        .expect("claim must succeed once cached free-list slabs are trimmed");
    ALLOC.set_cap(None);
    drop(recovered);
    let _ = arb2.trim_free_list();
    assert_eq!(arb2.snapshot().total_used_bytes, 0);

    // 2. Deterministic fail-at-k on `try_claim_work_slab`, `try_claim_write_buffer_slab`, and
    //    `try_claim_cache_slab`: k=0 must fail cleanly and roll back accounting to 0.
    ALLOC.reset_injected_failures();
    for k in 0..3u64 {
        ALLOC.set_fail_after(Some(k));
        let res = arb.try_claim_work_slab();
        ALLOC.clear_fail_after();
        if k == 0 {
            assert!(res.is_err(), "try_claim_work_slab must return Err at k=0");
        }
        if let Ok(ws) = res {
            drop(ws);
            let _ = arb.trim_free_list();
        }
        assert_eq!(
            arb.snapshot().work_slab_bytes,
            0,
            "work_slab_bytes must roll back to 0 at k={k}"
        );

        ALLOC.set_fail_after(Some(k));
        let res_wb = arb.try_claim_write_buffer_slab();
        ALLOC.clear_fail_after();
        if k == 0 {
            assert!(
                res_wb.is_err(),
                "try_claim_write_buffer_slab must return Err at k=0"
            );
        }
        if let Ok(wb) = res_wb {
            drop(wb);
            let _ = arb.trim_free_list();
        }
        assert_eq!(
            arb.snapshot().write_buffer_bytes,
            0,
            "write_buffer_bytes must roll back to 0 at k={k}"
        );

        ALLOC.set_fail_after(Some(k));
        let res_c = arb.try_claim_cache_slab();
        ALLOC.clear_fail_after();
        if k == 0 {
            assert!(
                res_c.is_err(),
                "try_claim_cache_slab must return Err at k=0"
            );
        }
        if let Ok(slab) = res_c {
            arb.return_cache_slab(slab);
            let _ = arb.trim_free_list();
        }
        assert_eq!(
            arb.snapshot().cache_slab_bytes,
            0,
            "cache_slab_bytes must roll back to 0 at k={k}"
        );
    }
    assert!(
        ALLOC.injected_failures() >= 3,
        "expected deterministic fail_after injections to trip"
    );

    // 3. SizeClassSlabCache::insert under fail-at-k (metadata pre-reserve steps k = 0..5) and
    //    tight cap (+64 KiB, blocking the 128 KiB physical `Slab::try_allocate`) degrades cleanly
    //    without aborting or leaking accounting.
    let payload = vec![0x77u8; 4096];
    let mut saw_skip = 0usize;
    for k in 0..5u64 {
        let cache = SizeClassSlabCache::new(Arc::clone(&arb));
        let _ = arb.trim_free_list();
        ALLOC.set_fail_after(Some(k));
        let ins = cache.insert(
            SlabCacheKey::for_file(FileId(99), k * 4096, 0),
            SlabEntryTag::DataBlock,
            &payload,
        );
        ALLOC.clear_fail_after();
        if ins.is_err() {
            saw_skip += 1;
        }
        cache
            .insert(
                SlabCacheKey::for_file(FileId(99), 1000 + k * 4096, 0),
                SlabEntryTag::DataBlock,
                &payload,
            )
            .expect("insert after disarm");
        drop(cache);
        assert_eq!(
            arb.snapshot().total_used_bytes,
            0,
            "total_used_bytes must return to 0 after drop at k={k}"
        );
    }
    assert_eq!(
        saw_skip, 5,
        "every metadata pre-reserve step k=0..5 must skip cleanly"
    );

    // Tight one-shot 64 KiB cap allows small metadata allocations, trips on the 128 KiB
    // `Slab::try_allocate` attempt (with empty free-list, no wasted retry), and proves clean
    // `Err` degradation + zero accounting leak.
    let cache = SizeClassSlabCache::new(Arc::clone(&arb));
    let _ = arb.trim_free_list();
    let inj_before = ALLOC.injected_failures();
    ALLOC.set_cap(Some(ALLOC.live() + (64 * 1024)));
    let ins_capped = cache.insert(
        SlabCacheKey::for_file(FileId(100), 0, 0),
        SlabEntryTag::DataBlock,
        &payload,
    );
    ALLOC.set_cap(None);
    assert!(
        ins_capped.is_err(),
        "64 KiB cap must fail 128 KiB Slab::try_allocate cleanly"
    );
    assert!(
        ALLOC.injected_failures() > inj_before,
        "64 KiB cap must trip on 128 KiB Slab::try_allocate"
    );
    assert_eq!(arb.snapshot().cache_slab_bytes, 0);
    drop(cache);
    assert_eq!(arb.snapshot().total_used_bytes, 0);
}
