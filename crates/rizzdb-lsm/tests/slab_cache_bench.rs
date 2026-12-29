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
                for step in 0..ops_per_thread {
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
                    local.push(t0.elapsed().as_nanos() as u64);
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
    let p99_ns = lats[(lats.len() * 99) / 100];
    let max_p99 = if cfg!(debug_assertions) {
        Duration::from_millis(5)
    } else {
        Duration::from_micros(50)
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
