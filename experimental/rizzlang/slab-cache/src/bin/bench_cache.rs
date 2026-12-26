//! Track 1 v2 Head-to-Head Benchmark: RizzLang `SlabCache` v2 (2-into-1 LSA merge compaction +
//! lock-free `MemoryArbitrator` + cooperative `SpillingSorter`) vs. production `BlockCache`.
#![allow(clippy::disallowed_methods)]

use std::sync::Arc;
use std::thread;
use std::time::Instant;

use rand::RngExt;
use rand::SeedableRng;
use rand_chacha::ChaCha8Rng;
use rizzdb_core::{CountingAlloc, MemoryClass, MemoryManager, QueryAllocScope, QueryAllocStats};
use rizzdb_log::files::FileId;
use rizzdb_lsm::cache::BlockCache;
use rizzlang_slab_cache::{
    CacheKey, DEFAULT_SLAB_BYTES, EntryTag, MemoryArbitrator, SizeClassSlabCache, SlabCache,
    SpillingSorter,
};

#[global_allocator]
static ALLOC: CountingAlloc = CountingAlloc::new();

fn rss_bytes() -> u64 {
    let Ok(statm) = std::fs::read_to_string("/proc/self/statm") else {
        return 0;
    };
    let pages: u64 = statm
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    pages * 4096
}

fn p99_ns(samples: &mut [u64]) -> u64 {
    if samples.is_empty() {
        return 0;
    }
    samples.sort_unstable();
    let idx = ((samples.len() - 1) * 99) / 100;
    samples[idx]
}

fn generate_mixed_payloads(
    rng: &mut ChaCha8Rng,
    count: usize,
    include_large: bool,
) -> Vec<Vec<u8>> {
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let len = if include_large {
            match i % 20 {
                0..=11 => 4 * 1024,   // 60%: 4 KiB LZ4 compressed blocks
                12..=17 => 16 * 1024, // 30%: 16 KiB raw entries blocks
                18 => 48 * 1024,      //  5%: 48 KiB column chunk (inline)
                _ => 192 * 1024,      //  5%: 192 KiB large Bloom / row-group chunk (Large tier)
            }
        } else {
            match i % 10 {
                0..=5 => 4 * 1024,  // 60%: 4 KiB LZ4
                6..=8 => 16 * 1024, // 30%: 16 KiB entries
                _ => 48 * 1024,     // 10%: 48 KiB column chunk
            }
        };
        let fill = rng.random::<u8>() | 1;
        out.push(vec![fill; len]);
    }
    out
}

fn run_cache_scenario(
    name: &str,
    budget_bytes: u64,
    ops: usize,
    key_space: usize,
    include_large: bool,
) {
    println!(
        "\n=== H1.1 {name} (budget = {} MiB, ops = {ops}, keys = {key_space}, large={include_large}) ===",
        budget_bytes / (1024 * 1024)
    );
    let mut rng = ChaCha8Rng::seed_from_u64(0x5249_5a5a);
    let payloads = generate_mixed_payloads(&mut rng, key_space, include_large);

    let mut trace = Vec::with_capacity(ops);
    let hot_cut = (key_space / 7).max(1);
    for _ in 0..ops {
        let r: u32 = rng.random_range(0..100);
        let k = if r < 70 {
            rng.random_range(0..hot_cut)
        } else {
            rng.random_range(0..key_space)
        };
        trace.push(k);
    }

    // --- 1. SlabCache v2 (fair budget: work_reserve = 0 for cache-only parity test) ---
    {
        let base_live = ALLOC.live();
        ALLOC.reset_peak();
        let qstats = QueryAllocStats::new();
        let _scope = QueryAllocScope::enter(Arc::clone(&qstats));

        let arb = MemoryArbitrator::new(budget_bytes, DEFAULT_SLAB_BYTES, 0);
        let cache = SlabCache::new(Arc::clone(&arb));
        let mut lat = Vec::with_capacity(ops);
        let t0 = Instant::now();

        for &k_idx in &trace {
            let ck = CacheKey {
                file_id: (k_idx as u64 / 64) + 1,
                offset: (k_idx as u64) * 4096,
                part: 1,
            };
            let op_t = Instant::now();
            if cache.get_with(ck, |_, b| b.len()).is_none() {
                let _ = cache.insert(ck, EntryTag::CheckedChunk, &payloads[k_idx]);
            }
            lat.push(op_t.elapsed().as_nanos() as u64);
        }

        let elapsed = t0.elapsed();
        let st = cache.stats();
        let snap = arb.snapshot();
        let alloc_snap = qstats.snapshot();
        let live_delta = ALLOC.live().saturating_sub(base_live) as u64;
        let peak_delta = ALLOC.peak().saturating_sub(base_live) as u64;
        let accounted_total = st.resident_bytes + snap.free_list_bytes;
        let drift_pct = if live_delta > 0 {
            ((live_delta as f64 - accounted_total as f64).abs() / live_delta as f64) * 100.0
        } else {
            0.0
        };

        println!(
            "  [SlabCache v2] time={:.1}ms  ops/s={:.0}  p99={:.2}us  hit_rate={:.1}%",
            elapsed.as_secs_f64() * 1e3,
            ops as f64 / elapsed.as_secs_f64(),
            p99_ns(&mut lat) as f64 / 1e3,
            100.0 * st.hits as f64 / (st.hits + st.misses).max(1) as f64,
        );
        println!(
            "                 resident={:.2}MiB (data={:.2} meta={:.2} large={:.2}) + freelist={:.2}MiB  actual_heap={:.2}MiB  peak={:.2}MiB  drift={:.2}%  rss={:.1}MiB",
            st.resident_bytes as f64 / (1024.0 * 1024.0),
            st.data_slab_bytes as f64 / (1024.0 * 1024.0),
            st.meta_bytes as f64 / (1024.0 * 1024.0),
            st.large_bytes as f64 / (1024.0 * 1024.0),
            snap.free_list_bytes as f64 / (1024.0 * 1024.0),
            live_delta as f64 / (1024.0 * 1024.0),
            peak_delta as f64 / (1024.0 * 1024.0),
            drift_pct,
            rss_bytes() as f64 / (1024.0 * 1024.0),
        );
        println!(
            "                 alloc_count={}  alloc_total={:.1}MiB  os_slabs={}  reused_slabs={}  compactions={} ({:.1}MiB)  evictions={}",
            alloc_snap.alloc_count,
            alloc_snap.alloc_bytes as f64 / (1024.0 * 1024.0),
            snap.slabs_allocated_from_os,
            snap.slabs_reused_from_freelist,
            st.compactions,
            st.bytes_compacted as f64 / (1024.0 * 1024.0),
            st.evictions,
        );
        drop(cache);
        arb.trim_free_list();
    }

    // --- 2. SizeClassSlabCache v3 (zero compaction copies on steady-state churn!) ---
    {
        let base_live = ALLOC.live();
        ALLOC.reset_peak();
        let qstats = QueryAllocStats::new();
        let _scope = QueryAllocScope::enter(Arc::clone(&qstats));

        let arb = MemoryArbitrator::new(budget_bytes, DEFAULT_SLAB_BYTES, 0);
        let cache = SizeClassSlabCache::new(Arc::clone(&arb));
        let mut lat = Vec::with_capacity(ops);
        let t0 = Instant::now();

        for &k_idx in &trace {
            let ck = CacheKey {
                file_id: (k_idx as u64 / 64) + 1,
                offset: (k_idx as u64) * 4096,
                part: 1,
            };
            let op_t = Instant::now();
            if cache.get_with(ck, |_, b| b.len()).is_none() {
                let _ = cache.insert(ck, EntryTag::CheckedChunk, &payloads[k_idx]);
            }
            lat.push(op_t.elapsed().as_nanos() as u64);
        }

        let elapsed = t0.elapsed();
        let st = cache.stats();
        let snap = arb.snapshot();
        let alloc_snap = qstats.snapshot();
        let live_delta = ALLOC.live().saturating_sub(base_live) as u64;
        let peak_delta = ALLOC.peak().saturating_sub(base_live) as u64;
        let accounted_total = st.resident_bytes + snap.free_list_bytes;
        let drift_pct = if live_delta > 0 {
            ((live_delta as f64 - accounted_total as f64).abs() / live_delta as f64) * 100.0
        } else {
            0.0
        };

        println!(
            "  [SizeClass v3] time={:.1}ms  ops/s={:.0}  p99={:.2}us  hit_rate={:.1}%",
            elapsed.as_secs_f64() * 1e3,
            ops as f64 / elapsed.as_secs_f64(),
            p99_ns(&mut lat) as f64 / 1e3,
            100.0 * st.hits as f64 / (st.hits + st.misses).max(1) as f64,
        );
        println!(
            "                 resident={:.2}MiB (data={:.2} meta={:.2} large={:.2}) + freelist={:.2}MiB  actual_heap={:.2}MiB  peak={:.2}MiB  drift={:.2}%  rss={:.1}MiB",
            st.resident_bytes as f64 / (1024.0 * 1024.0),
            st.data_slab_bytes as f64 / (1024.0 * 1024.0),
            st.meta_bytes as f64 / (1024.0 * 1024.0),
            st.large_bytes as f64 / (1024.0 * 1024.0),
            snap.free_list_bytes as f64 / (1024.0 * 1024.0),
            live_delta as f64 / (1024.0 * 1024.0),
            peak_delta as f64 / (1024.0 * 1024.0),
            drift_pct,
            rss_bytes() as f64 / (1024.0 * 1024.0),
        );
        println!(
            "                 alloc_count={}  alloc_total={:.1}MiB  os_slabs={}  reused_slabs={}  reformats={}  evictions={}",
            alloc_snap.alloc_count,
            alloc_snap.alloc_bytes as f64 / (1024.0 * 1024.0),
            snap.slabs_allocated_from_os,
            snap.slabs_reused_from_freelist,
            st.slab_reformats,
            st.evictions,
        );
        drop(cache);
        arb.trim_free_list();
    }

    // --- 3. Production BlockCache ---
    {
        let base_live = ALLOC.live();
        ALLOC.reset_peak();
        let qstats = QueryAllocStats::new();
        let _scope = QueryAllocScope::enter(Arc::clone(&qstats));

        let mm = MemoryManager::new(budget_bytes);
        let cache = BlockCache::new(budget_bytes, mm.slot(MemoryClass::Cache));
        let mut lat = Vec::with_capacity(ops);
        let t0 = Instant::now();

        for &k_idx in &trace {
            let fid = FileId((k_idx as u64 / 64) + 1);
            let off = (k_idx as u64) * 4096;
            let op_t = Instant::now();
            if cache.get_custom::<Box<[u8]>>(fid, off, 1).is_none() {
                let bytes = payloads[k_idx].clone().into_boxed_slice();
                let charge = bytes.len() as u64;
                cache.insert_custom(fid, off, 1, Arc::new(bytes), charge);
            }
            lat.push(op_t.elapsed().as_nanos() as u64);
        }

        let elapsed = t0.elapsed();
        let st = cache.stats();
        let alloc_snap = qstats.snapshot();
        let live_delta = ALLOC.live().saturating_sub(base_live) as u64;
        let peak_delta = ALLOC.peak().saturating_sub(base_live) as u64;
        let drift_pct = if live_delta > 0 {
            ((live_delta as f64 - st.bytes as f64).abs() / live_delta as f64) * 100.0
        } else {
            0.0
        };

        println!(
            "  [BlockCache  ] time={:.1}ms  ops/s={:.0}  p99={:.2}us  hit_rate={:.1}%",
            elapsed.as_secs_f64() * 1e3,
            ops as f64 / elapsed.as_secs_f64(),
            p99_ns(&mut lat) as f64 / 1e3,
            100.0 * st.hits as f64 / (st.hits + st.misses).max(1) as f64,
        );
        println!(
            "                 reported={:.2}MiB  actual_heap={:.2}MiB  peak={:.2}MiB  drift={:.2}%  rss={:.1}MiB",
            st.bytes as f64 / (1024.0 * 1024.0),
            live_delta as f64 / (1024.0 * 1024.0),
            peak_delta as f64 / (1024.0 * 1024.0),
            drift_pct,
            rss_bytes() as f64 / (1024.0 * 1024.0),
        );
        println!(
            "                 alloc_count={}  alloc_total={:.1}MiB  evictions={}",
            alloc_snap.alloc_count,
            alloc_snap.alloc_bytes as f64 / (1024.0 * 1024.0),
            st.evictions,
        );
    }
}

/// H1.2: Shifting size distribution (4 KiB -> 16 KiB -> 48 KiB -> 4 KiB) under a hard cap.
fn run_phase_shift_test() {
    let budget = 32 * 1024 * 1024u64;
    let phases = [4 * 1024usize, 16 * 1024, 48 * 1024, 4 * 1024];
    println!(
        "\n=== H1.2 Phase-Shift Size Distribution (32 MiB budget: 4K -> 16K -> 48K -> 4K) ==="
    );

    // SlabCache v2 under hard CountingAlloc cap (+3 MiB margin for benchmark scaffolding).
    {
        let base_live = ALLOC.live();
        ALLOC.reset_peak();
        let qstats = QueryAllocStats::new();
        let _scope = QueryAllocScope::enter(Arc::clone(&qstats));
        let hard_cap = base_live + (budget as usize) + 3 * 1024 * 1024;
        ALLOC.set_cap(Some(hard_cap));

        let arb = MemoryArbitrator::new(budget, DEFAULT_SLAB_BYTES, 0);
        let cache = SlabCache::new(Arc::clone(&arb));
        for (p_idx, &sz) in phases.iter().enumerate() {
            let payload = vec![(p_idx as u8) + 1; sz];
            for i in 0..4_000u64 {
                let k = CacheKey {
                    file_id: (p_idx as u64) + 1,
                    offset: i * (sz as u64),
                    part: 0,
                };
                let _ = cache.insert(k, EntryTag::RawBlock, &payload);
            }
        }
        ALLOC.set_cap(None);
        let st = cache.stats();
        let snap = arb.snapshot();
        let alloc_snap = qstats.snapshot();
        let peak_delta = ALLOC.peak().saturating_sub(base_live) as u64;
        println!(
            "  [SlabCache v2] PASSED hard cap! resident={:.2}MiB  peak_heap={:.2}MiB  alloc_count={}  os_slabs={}  compactions={}  rss={:.1}MiB",
            st.resident_bytes as f64 / (1024.0 * 1024.0),
            peak_delta as f64 / (1024.0 * 1024.0),
            alloc_snap.alloc_count,
            snap.slabs_allocated_from_os,
            st.compactions,
            rss_bytes() as f64 / (1024.0 * 1024.0),
        );
        drop(cache);
        arb.trim_free_list();
    }

    // SizeClassSlabCache v3 under the same hard CountingAlloc cap.
    {
        let base_live = ALLOC.live();
        ALLOC.reset_peak();
        let qstats = QueryAllocStats::new();
        let _scope = QueryAllocScope::enter(Arc::clone(&qstats));
        let hard_cap = base_live + (budget as usize) + 3 * 1024 * 1024;
        ALLOC.set_cap(Some(hard_cap));

        let arb = MemoryArbitrator::new(budget, DEFAULT_SLAB_BYTES, 0);
        let cache = SizeClassSlabCache::new(Arc::clone(&arb));
        for (p_idx, &sz) in phases.iter().enumerate() {
            let payload = vec![(p_idx as u8) + 1; sz];
            for i in 0..4_000u64 {
                let k = CacheKey {
                    file_id: (p_idx as u64) + 1,
                    offset: i * (sz as u64),
                    part: 0,
                };
                let _ = cache.insert(k, EntryTag::RawBlock, &payload);
            }
        }
        ALLOC.set_cap(None);
        let st = cache.stats();
        let snap = arb.snapshot();
        let alloc_snap = qstats.snapshot();
        let peak_delta = ALLOC.peak().saturating_sub(base_live) as u64;
        println!(
            "  [SizeClass v3] PASSED hard cap! resident={:.2}MiB  peak_heap={:.2}MiB  alloc_count={}  os_slabs={}  reformats={}  rss={:.1}MiB",
            st.resident_bytes as f64 / (1024.0 * 1024.0),
            peak_delta as f64 / (1024.0 * 1024.0),
            alloc_snap.alloc_count,
            snap.slabs_allocated_from_os,
            st.slab_reformats,
            rss_bytes() as f64 / (1024.0 * 1024.0),
        );
        drop(cache);
        arb.trim_free_list();
    }

    // BlockCache comparison on same 4 phases.
    {
        let base_live = ALLOC.live();
        ALLOC.reset_peak();
        let qstats = QueryAllocStats::new();
        let _scope = QueryAllocScope::enter(Arc::clone(&qstats));

        let mm = MemoryManager::new(budget);
        let cache = BlockCache::new(budget, mm.slot(MemoryClass::Cache));
        for (p_idx, &sz) in phases.iter().enumerate() {
            let payload = vec![(p_idx as u8) + 1; sz];
            for i in 0..4_000u64 {
                let bytes = payload.clone().into_boxed_slice();
                cache.insert_custom(
                    FileId((p_idx as u64) + 1),
                    i * (sz as u64),
                    0,
                    Arc::new(bytes),
                    sz as u64,
                );
            }
        }
        let st = cache.stats();
        let alloc_snap = qstats.snapshot();
        let peak_delta = ALLOC.peak().saturating_sub(base_live) as u64;
        println!(
            "  [BlockCache  ] reported={:.2}MiB  peak_heap={:.2}MiB  alloc_count={}  rss={:.1}MiB",
            st.bytes as f64 / (1024.0 * 1024.0),
            peak_delta as f64 / (1024.0 * 1024.0),
            alloc_snap.alloc_count,
            rss_bytes() as f64 / (1024.0 * 1024.0),
        );
    }
}

/// H1.3: 3-Way Dynamic Handover (Cache + WriteBuffer + Spilling Sort > 2x RAM) under hard OOM cap!
fn run_three_way_spill_demo() {
    let budget = 32 * 1024 * 1024u64;
    println!(
        "\n=== H1.3 3-Way Arbitration (32 MiB hard cap: Cache + 8 MiB WriteBuffer + 64 MiB Spilling Sort) ==="
    );
    let base_live = ALLOC.live();
    ALLOC.reset_peak();
    // Strict OS-level hard cap at budget + 4 MiB margin for BufWriter/BinaryHeap/test stack.
    ALLOC.set_cap(Some(base_live + (budget as usize) + 4 * 1024 * 1024));

    let arb = MemoryArbitrator::new(budget, DEFAULT_SLAB_BYTES, budget / 20);
    let cache = Arc::new(SlabCache::new(Arc::clone(&arb)));
    let payload = vec![0x77u8; 8 * 1024];

    // 1. Idle DB: Cache fills ~92% RAM.
    for i in 0..4_500u64 {
        let _ = cache.insert(
            CacheKey {
                file_id: (i / 128) + 1,
                offset: i * 8192,
                part: 0,
            },
            EntryTag::RawBlock,
            &payload,
        );
    }
    println!(
        "  1. Idle DB          : cache={:.2}MiB ({:.1}%), total={:.2}MiB / 32.00MiB",
        arb.cache_used_bytes() as f64 / (1024.0 * 1024.0),
        100.0 * arb.cache_used_bytes() as f64 / budget as f64,
        arb.snapshot().total_used_bytes as f64 / (1024.0 * 1024.0),
    );

    // 2. WriteBuffer claims 8 MiB (64 slabs) + 64 MiB external sort (4M rows = 2x total RAM!).
    let t0 = Instant::now();
    let pressure = arb.reserve_work_pressure(8 * 1024 * 1024);
    cache.shrink_to_watermark();
    drop(pressure);
    let mut wb_slabs = Vec::with_capacity(64);
    for _ in 0..64 {
        wb_slabs.push(arb.try_claim_write_buffer_slab().expect("wb slab"));
    }
    let wb_handover_ms = t0.elapsed().as_secs_f64() * 1e3;

    let tmp = tempfile::tempdir().expect("tempdir");
    let t_sort = Instant::now();
    let mut sorter = SpillingSorter::new(
        Arc::clone(&arb),
        Arc::clone(&cache),
        tmp.path().to_path_buf(),
        128, // up to 16 MiB query slabs before spilling
    );
    let n_rows = 4_000_000u64; // 64 MiB raw row data!
    for i in 0..n_rows {
        let k = i.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ 0xdead_beef;
        sorter.push(k, i).expect("cooperative spill, never OOM");
    }
    let mut prev = 0u64;
    let mut emitted = 0u64;
    let sort_stats = sorter
        .finish(|k, _| {
            if emitted > 0 {
                assert!(k >= prev);
            }
            prev = k;
            emitted += 1;
        })
        .expect("merge finish");
    let sort_ms = t_sort.elapsed().as_secs_f64() * 1e3;

    ALLOC.set_cap(None);
    let peak_delta = ALLOC.peak().saturating_sub(base_live) as u64;
    let snap = arb.snapshot();
    println!(
        "  2. 8 MiB WB handover: {:.2}ms | 64 MiB sort: {:.0}ms (rows={}, spills={}, spilled={:.1}MiB, peak_query_slabs={})",
        wb_handover_ms,
        sort_ms,
        sort_stats.rows_emitted,
        sort_stats.spill_runs,
        sort_stats.spilled_bytes as f64 / (1024.0 * 1024.0),
        sort_stats.peak_work_slabs,
    );
    println!(
        "  3. Hard-cap verified: peak_heap={:.2}MiB <= 36.00MiB cap! (os_slabs={}, reused_slabs={})",
        peak_delta as f64 / (1024.0 * 1024.0),
        snap.slabs_allocated_from_os,
        snap.slabs_reused_from_freelist,
    );

    drop(wb_slabs);
    drop(cache);
    arb.trim_free_list();
}

/// H1.4: 8-thread concurrent pin + scan churn + query burst P99 benchmark.
fn run_pin_stress_p99() {
    let budget = 32 * 1024 * 1024u64;
    println!("\n=== H1.4 8-Thread Pin-Starvation & P99 Stress (32 MiB budget) ===");
    let arb = MemoryArbitrator::new(budget, DEFAULT_SLAB_BYTES, budget / 10);
    let cache = Arc::new(SlabCache::new(Arc::clone(&arb)));

    // Seed 500 initial keys.
    let seed_buf = vec![0x42u8; 8 * 1024];
    for i in 0..500u64 {
        let _ = cache.insert(
            CacheKey {
                file_id: 1,
                offset: i * 8192,
                part: 0,
            },
            EntryTag::RawBlock,
            &seed_buf,
        );
    }

    let mut handles = Vec::new();
    for tid in 0..8u64 {
        let c = Arc::clone(&cache);
        let a = Arc::clone(&arb);
        handles.push(thread::spawn(move || {
            let mut rng = ChaCha8Rng::seed_from_u64(0x1234 + tid);
            let buf = vec![(tid as u8) | 0x80; 8 * 1024];
            let mut lats = Vec::with_capacity(10_000);
            for step in 0..10_000u64 {
                let k = CacheKey {
                    file_id: (tid % 4) + 1,
                    offset: (rng.random_range(0..2_000u64)) * 8192,
                    part: 0,
                };
                // Hold a random pin every 500 steps across several inserts.
                let _pin = if step % 500 == 0 {
                    c.pin(CacheKey {
                        file_id: 1,
                        offset: (tid * 37) * 8192,
                        part: 0,
                    })
                } else {
                    None
                };
                let t = Instant::now();
                if c.get_with(k, |_, b| b.len()).is_none() {
                    let _ = c.insert(k, EntryTag::RawBlock, &buf);
                }
                lats.push(t.elapsed().as_nanos() as u64);
                if step % 100 == 0 {
                    c.poll_shrink();
                }
                if step % 200 == 0 {
                    let _ws = a.try_claim_work_slab();
                }
            }
            lats
        }));
    }

    let mut all_lats = Vec::with_capacity(80_000);
    for h in handles {
        all_lats.extend(h.join().expect("thread ok"));
    }
    let p99_us = p99_ns(&mut all_lats) as f64 / 1e3;
    let st = cache.stats();
    let snap = arb.snapshot();
    println!(
        "  [SlabCache v2 (LSA)] ops=80000  p99={:.2}us  pinned_skips={}  compactions={}  evictions={}  total_used={:.2}MiB/{:.2}MiB",
        p99_us,
        st.pinned_skips,
        st.compactions,
        st.evictions,
        snap.total_used_bytes as f64 / (1024.0 * 1024.0),
        budget as f64 / (1024.0 * 1024.0),
    );
    drop(cache);
    arb.trim_free_list();

    // SizeClassSlabCache v3 under identical 8-thread pin + churn + query workload.
    let arb3 = MemoryArbitrator::new(budget, DEFAULT_SLAB_BYTES, budget / 10);
    let cache3 = Arc::new(SizeClassSlabCache::new(Arc::clone(&arb3)));
    for i in 0..500u64 {
        let _ = cache3.insert(
            CacheKey {
                file_id: 1,
                offset: i * 8192,
                part: 0,
            },
            EntryTag::RawBlock,
            &seed_buf,
        );
    }
    let mut handles3 = Vec::new();
    for tid in 0..8u64 {
        let c = Arc::clone(&cache3);
        let a = Arc::clone(&arb3);
        handles3.push(thread::spawn(move || {
            let mut rng = ChaCha8Rng::seed_from_u64(0x1234 + tid);
            let buf = vec![(tid as u8) | 0x80; 8 * 1024];
            let mut lats = Vec::with_capacity(10_000);
            for step in 0..10_000u64 {
                let k = CacheKey {
                    file_id: (tid % 4) + 1,
                    offset: (rng.random_range(0..2_000u64)) * 8192,
                    part: 0,
                };
                let _pin = if step % 500 == 0 {
                    c.pin(CacheKey {
                        file_id: 1,
                        offset: (tid * 37) * 8192,
                        part: 0,
                    })
                } else {
                    None
                };
                let t = Instant::now();
                if c.get_with(k, |_, b| b.len()).is_none() {
                    let _ = c.insert(k, EntryTag::RawBlock, &buf);
                }
                lats.push(t.elapsed().as_nanos() as u64);
                if step % 100 == 0 {
                    c.poll_shrink();
                }
                if step % 200 == 0 {
                    let _ws = a.try_claim_work_slab();
                }
            }
            lats
        }));
    }
    let mut all_lats3 = Vec::with_capacity(80_000);
    for h in handles3 {
        all_lats3.extend(h.join().expect("thread ok"));
    }
    let p99_us3 = p99_ns(&mut all_lats3) as f64 / 1e3;
    let st3 = cache3.stats();
    let snap3 = arb3.snapshot();
    println!(
        "  [SizeClass v3      ] ops=80000  p99={:.2}us  pinned_skips={}  reformats={}  evictions={}  total_used={:.2}MiB/{:.2}MiB",
        p99_us3,
        st3.pinned_skips,
        st3.slab_reformats,
        st3.evictions,
        snap3.total_used_bytes as f64 / (1024.0 * 1024.0),
        budget as f64 / (1024.0 * 1024.0),
    );
}

fn main() {
    run_cache_scenario(
        "Inline-Only (16 MiB)",
        16 * 1024 * 1024,
        80_000,
        3_000,
        false,
    );
    run_cache_scenario(
        "Mixed + Large (16 MiB)",
        16 * 1024 * 1024,
        80_000,
        3_000,
        true,
    );
    run_cache_scenario(
        "Mixed + Large (64 MiB)",
        64 * 1024 * 1024,
        150_000,
        12_000,
        true,
    );
    run_phase_shift_test();
    run_three_way_spill_demo();
    run_pin_stress_p99();
}
