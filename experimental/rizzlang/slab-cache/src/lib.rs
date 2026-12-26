//! RizzLang Phase-B Prototype: 128 KiB Relocatable `SlabCache` + Lock-Free `MemoryArbitrator`.

pub mod arbitrator;
pub mod cache;
pub mod size_class;
pub mod spill;
#[cfg(kani)]
mod verify_kani;
pub mod wire;

pub use arbitrator::{
    ArbitratorSnapshot, DEFAULT_SLAB_BYTES, MemoryArbitrator, OutOfMemory, Slab, WorkPressureGuard,
    WorkSlab,
};
pub use cache::{
    CacheKey, DEFAULT_COMPACT_BUDGET_BYTES, DEFAULT_SHARDS, EntryPin, EntryTag, InsertSkip,
    SlabCache, SlabCacheStats,
};
pub use size_class::{
    CLASS_SLOT_BYTES, NUM_CLASSES, SizeClassPin, SizeClassSlabCache, SizeClassStats,
};
pub use spill::{SpillSortStats, SpillingSorter};
pub use wire::{BloomHeader, BloomView, RunFooter, RunHeader, WireErr, probes_for};

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::thread;

    fn key(file_id: u64, offset: u64, part: u32) -> CacheKey {
        CacheKey {
            file_id,
            offset,
            part,
        }
    }

    #[test]
    fn tight_16_mib_budget_all_16_shards_usable() {
        let budget = 16 * 1024 * 1024;
        let arb = MemoryArbitrator::new(budget, DEFAULT_SLAB_BYTES, budget / 20);
        let cache = SlabCache::new(Arc::clone(&arb));

        let payload = vec![0xABu8; 4096];
        let mut hit_shards = [false; DEFAULT_SHARDS];
        for i in 0..2000u64 {
            let k = key(1, i * 4096, 0);
            hit_shards[cache.shard_idx(k)] = true;
            cache
                .insert(k, EntryTag::RawBlock, &payload)
                .expect("4 KiB insert fits on 16 MiB budget");
        }
        assert!(
            hit_shards.iter().all(|&seen| seen),
            "3-field hash must spread blocks of a single file across all 16 shards"
        );

        let st = cache.stats();
        let snap = arb.snapshot();
        assert!(snap.total_used_bytes <= budget);
        assert_eq!(
            st.resident_bytes,
            snap.cache_slab_bytes + snap.cache_meta_bytes + snap.cache_large_bytes
        );
        assert!(st.entries_count > 1500);
    }

    #[test]
    fn large_object_rejected_up_front_without_wiping_cache() {
        let budget = 4 * 1024 * 1024;
        let arb = MemoryArbitrator::new(budget, 64 * 1024, 256 * 1024);
        let cache = SlabCache::with_shards(Arc::clone(&arb), 4, 128 * 1024);

        let small = vec![7u8; 4096];
        for i in 0..100u64 {
            cache
                .insert(key(1, i * 4096, 0), EntryTag::RawBlock, &small)
                .expect("insert small");
        }
        let before = cache.stats().entries_count;
        assert_eq!(before, 100);

        // Oversized payload > shard_cap must fail immediately with zero evictions!
        let huge = vec![9u8; 2 * 1024 * 1024];
        assert_eq!(
            cache.insert(key(2, 0, 0), EntryTag::BloomFilter, &huge),
            Err(InsertSkip::TooLargeForShard)
        );
        assert_eq!(cache.stats().entries_count, before);
        assert_eq!(cache.stats().evictions, 0);
    }

    #[test]
    fn large_object_tier_stores_and_evicts_cleanly() {
        let budget = 4 * 1024 * 1024;
        let arb = MemoryArbitrator::new(budget, 64 * 1024, 256 * 1024);
        let cache = SlabCache::with_shards(Arc::clone(&arb), 1, 128 * 1024);

        // 200 KiB > max_inline (32 KiB) -> stored in Large tier.
        let large = vec![0x5Au8; 200 * 1024];
        for i in 0..30u64 {
            cache
                .insert(key(10, i, 2), EntryTag::BloomFilter, &large)
                .expect("large insert fits within 1-shard budget");
        }
        let st = cache.stats();
        assert!(st.large_bytes > 0);
        assert!(arb.snapshot().total_used_bytes <= budget);
        assert!(st.evictions > 0);

        // Most recent key must be readable with exact bytes.
        let got = cache.get_with(key(10, 29, 2), |tag, b| {
            assert_eq!(tag, EntryTag::BloomFilter);
            b.len()
        });
        assert_eq!(got, Some(200 * 1024));
    }

    #[test]
    fn pin_skipping_eviction_never_starves_shard() {
        let budget = 1024 * 1024; // 1 MiB
        let arb = MemoryArbitrator::new(budget, 64 * 1024, 64 * 1024);
        let cache = SlabCache::with_shards(Arc::clone(&arb), 1, 128 * 1024);

        let k0 = key(1, 0, 0);
        let payload0 = vec![0x11u8; 8192];
        cache.insert(k0, EntryTag::RawBlock, &payload0).unwrap();

        // Pin the oldest (LRU head) entry!
        let _pin = cache.pin(k0).expect("entry present");

        // Now insert 4 MiB of churn: eviction MUST skip `k0` and evict newer unpinned entries.
        let payload = vec![0x22u8; 8192];
        for i in 1..500u64 {
            let _ = cache.insert(key(1, i * 8192, 0), EntryTag::RawBlock, &payload);
        }

        let st = cache.stats();
        assert!(
            st.pinned_skips > 0,
            "eviction must encounter and skip the pinned LRU head"
        );
        assert!(
            st.evictions > 300,
            "pinned head must NOT block evicting the rest of the shard"
        );
        assert!(arb.snapshot().total_used_bytes <= budget);

        // Pinned entry must still be intact with exact original bytes!
        let still_there = cache.get_with(k0, |_, b| b == payload0.as_slice());
        assert_eq!(still_there, Some(true));
    }

    #[test]
    fn compaction_relocates_live_entries_without_corrupting_reads() {
        let budget = 2 * 1024 * 1024;
        let arb = MemoryArbitrator::new(budget, 64 * 1024, 64 * 1024);
        let cache = SlabCache::with_shards(Arc::clone(&arb), 1, 256 * 1024);

        // Insert 160 x 8 KiB entries (~1.28 MiB), creating fragmented slabs as we overwrite/evict.
        for i in 0..400u64 {
            let byte = (i % 251) as u8;
            let payload = vec![byte; 8192];
            cache
                .insert(key(1, i, 0), EntryTag::CheckedChunk, &payload)
                .unwrap();
        }

        // Verify every surviving entry returns the exact byte pattern for its key.
        let mut verified = 0usize;
        for i in 0..400u64 {
            let expected = (i % 251) as u8;
            if let Some(ok) = cache.get_with(key(1, i, 0), |tag, bytes| {
                tag == EntryTag::CheckedChunk
                    && bytes.len() == 8192
                    && bytes.iter().all(|&b| b == expected)
            }) {
                assert!(ok, "corrupted bytes after relocation for key {i}");
                verified += 1;
            }
        }
        assert!(verified > 100);
        let st = cache.stats();
        assert!(st.compactions > 0 || st.evictions > 0);
        assert!(arb.snapshot().total_used_bytes <= budget);
        // Triggering pressure must return compacted slabs to the arbitrator.
        let p = arb.reserve_work_pressure(budget / 2);
        cache.shrink_to_watermark();
        drop(p);
        assert!(cache.stats().slabs_returned > 0);
    }

    #[test]
    fn dynamic_ram_handover_cache_to_query_and_back() {
        let budget = 16 * 1024 * 1024;
        let arb = MemoryArbitrator::new(budget, DEFAULT_SLAB_BYTES, budget / 20);
        let cache = SlabCache::new(Arc::clone(&arb));

        // Phase 1: Cache expands to ~90%+ of RAM when queries are idle.
        let payload = vec![0x33u8; 8192];
        for i in 0..2500u64 {
            let _ = cache.insert(key(1, i * 8192, 0), EntryTag::RawBlock, &payload);
        }
        let idle_cache = arb.cache_used_bytes();
        assert!(
            idle_cache >= (budget * 80) / 100,
            "idle cache should fill >=80% RAM, got {idle_cache}"
        );

        // Phase 2: Query requests 8 MiB (64 x 128 KiB slabs) via pressure guard + pull shrink.
        let want_slabs = 64usize;
        let pressure = arb.reserve_work_pressure((want_slabs * DEFAULT_SLAB_BYTES) as u64);
        cache.shrink_to_watermark();
        drop(pressure);

        let mut work_slabs = Vec::with_capacity(want_slabs);
        for _ in 0..want_slabs {
            work_slabs.push(
                arb.try_claim_work_slab()
                    .expect("cache yielded physical slabs cleanly to query"),
            );
        }
        let snap_mid = arb.snapshot();
        assert!(snap_mid.total_used_bytes <= budget);
        assert!(
            snap_mid.slabs_reused_from_freelist > 0,
            "query must physically reuse slabs returned by cache"
        );

        // Phase 3: Query finishes -> slabs return to free-list -> cache expands back!
        drop(work_slabs);
        for i in 2500..5000u64 {
            let _ = cache.insert(key(1, i * 8192, 0), EntryTag::RawBlock, &payload);
        }
        let regrown = arb.cache_used_bytes();
        assert!(
            regrown >= (budget * 80) / 100,
            "cache should regrow back >=80% after query ends, got {regrown}"
        );
    }

    #[test]
    #[allow(clippy::disallowed_methods)]
    fn concurrent_stress_zero_deadlock_and_hard_budget_holds() {
        let budget = 8 * 1024 * 1024;
        let arb = MemoryArbitrator::new(budget, 64 * 1024, 512 * 1024);
        let cache = Arc::new(SlabCache::new(Arc::clone(&arb)));

        let mut handles = Vec::new();
        for tid in 0..6u64 {
            let c = Arc::clone(&cache);
            let a = Arc::clone(&arb);
            handles.push(thread::spawn(move || {
                let buf = vec![(tid as u8) ^ 0x55; 4096];
                for step in 0..1000u64 {
                    let k = key(tid + 1, (step % 300) * 4096, 0);
                    if step % 3 == 0 {
                        let _ = c.insert(k, EntryTag::RawBlock, &buf);
                    } else {
                        let _ = c.get_with(k, |_, b| b.len());
                    }
                    if step % 25 == 0 {
                        c.poll_shrink();
                    }
                    if step % 50 == 0
                        && let Ok(ws) = a.try_claim_work_slab()
                    {
                        assert_eq!(ws.as_slice().len(), 64 * 1024);
                    }
                    assert!(a.snapshot().total_used_bytes <= budget);
                }
            }));
        }
        for h in handles {
            h.join().expect("worker thread panicked");
        }
        drop(cache);
        let final_snap = arb.snapshot();
        assert_eq!(final_snap.total_used_bytes, 0, "zero byte leak on drop");
    }

    #[test]
    fn phase_shift_size_distribution_stays_within_hard_budget() {
        let budget = 8 * 1024 * 1024;
        let arb = MemoryArbitrator::new(budget, DEFAULT_SLAB_BYTES, 0);
        let cache = SlabCache::new(Arc::clone(&arb));

        // Shift block sizes 4 KiB -> 16 KiB -> 48 KiB -> 4 KiB to trigger fragmentation & merges.
        let phases = [4 * 1024usize, 16 * 1024, 48 * 1024, 4 * 1024];
        for (p_idx, &sz) in phases.iter().enumerate() {
            let payload = vec![(p_idx as u8) + 1; sz];
            for i in 0..800u64 {
                let k = key((p_idx as u64) + 1, i * (sz as u64), 0);
                let _ = cache.insert(k, EntryTag::RawBlock, &payload);
            }
            let snap = arb.snapshot();
            assert!(
                snap.total_used_bytes <= budget,
                "phase {p_idx} breached hard budget"
            );
        }
        let st = cache.stats();
        assert!(
            st.compactions > 0,
            "phase shift must trigger 2-into-1 merges"
        );
    }

    #[test]
    fn cooperative_spilling_sort_exceeding_ram_produces_exact_sorted_output() {
        let budget = 4 * 1024 * 1024; // 4 MiB total RAM!
        let arb = MemoryArbitrator::new(budget, DEFAULT_SLAB_BYTES, 256 * 1024);
        let cache = Arc::new(SlabCache::new(Arc::clone(&arb)));

        // Fill cache first (~3.5 MiB).
        let blk = vec![0xAAu8; 8 * 1024];
        for i in 0..500u64 {
            let _ = cache.insert(key(1, i * 8192, 0), EntryTag::RawBlock, &blk);
        }

        // Hold 1 MiB in WriteBuffer simultaneously.
        let mut wb = Vec::new();
        let pressure = arb.reserve_work_pressure(1024 * 1024);
        cache.shrink_to_watermark();
        drop(pressure);
        for _ in 0..8 {
            wb.push(arb.try_claim_write_buffer_slab().expect("wb slab"));
        }

        // Now sort 600,000 rows = 9.6 MiB (> 2.4x total RAM!) via cooperative SpillingSorter!
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut sorter = SpillingSorter::new(
            Arc::clone(&arb),
            Arc::clone(&cache),
            tmp.path().to_path_buf(),
            12, // max 1.5 MiB per query before spilling
        );
        let n_rows = 600_000u64;
        let mut expected_sum = 0u128;
        for i in 0..n_rows {
            // Deterministic scrambled keys.
            let k = i.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ 0x5555_aaaa;
            let v = i;
            expected_sum += u128::from(v);
            sorter.push(k, v).expect("push must spill, never OOM");
            assert!(arb.snapshot().total_used_bytes <= budget);
        }

        let mut prev_k = 0u64;
        let mut actual_sum = 0u128;
        let mut count = 0u64;
        let stats = sorter
            .finish(|k, v| {
                if count > 0 {
                    assert!(k >= prev_k, "output not sorted at row {count}");
                }
                prev_k = k;
                actual_sum += u128::from(v);
                count += 1;
            })
            .expect("finish merge");

        assert_eq!(count, n_rows);
        assert_eq!(actual_sum, expected_sum);
        assert!(
            stats.spill_runs >= 4,
            "must have spilled multiple sorted runs"
        );
        assert!(stats.spilled_bytes > 5 * 1024 * 1024);
        drop(wb);
        drop(cache);
        assert_eq!(arb.snapshot().total_used_bytes, 0);
    }

    #[test]
    fn size_class_phase_shift_pin_skip_and_handover() {
        let budget = 8 * 1024 * 1024;
        let arb = MemoryArbitrator::new(budget, DEFAULT_SLAB_BYTES, 0);
        let cache = SizeClassSlabCache::new(Arc::clone(&arb));

        let k_pin = key(99, 0, 0);
        let p_pin = vec![0xEEu8; 4096];
        cache.insert(k_pin, EntryTag::RawBlock, &p_pin).unwrap();
        let _pin = cache.pin(k_pin).expect("pinned");

        // Phase shift across 4K -> 16K -> 48K -> 4K must reformat slabs cleanly without OOM or evicting k_pin.
        for (p_idx, &sz) in [4 * 1024usize, 16 * 1024, 48 * 1024, 4 * 1024]
            .iter()
            .enumerate()
        {
            let payload = vec![(p_idx as u8) + 1; sz];
            for i in 0..800u64 {
                let _ = cache.insert(
                    key((p_idx as u64) + 1, i * (sz as u64), 0),
                    EntryTag::RawBlock,
                    &payload,
                );
            }
            assert!(arb.snapshot().total_used_bytes <= budget);
        }

        // Pinned entry survived untouched.
        assert_eq!(
            cache.get_with(k_pin, |_, b| b == p_pin.as_slice()),
            Some(true)
        );
        assert!(cache.stats().slab_reformats > 0);

        // Handover 4 MiB to query cleanly.
        drop(_pin);
        let p = arb.reserve_work_pressure(4 * 1024 * 1024);
        cache.shrink_to_watermark();
        drop(p);
        let mut ws = Vec::new();
        for _ in 0..32 {
            ws.push(arb.try_claim_work_slab().expect("handover slab"));
        }
        drop(ws);
        drop(cache);
        assert_eq!(arb.snapshot().total_used_bytes, 0);
    }
}
