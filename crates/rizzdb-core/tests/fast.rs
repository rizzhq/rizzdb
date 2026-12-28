//! `CountingAlloc` verification of zero-DOM `O(depth)` streaming JSON extraction and
//! `TrackedVec`-backed flat-tape heap bounds (`ADR-0113`).

use std::alloc::System;
use std::sync::Arc;

use rizzdb_core::{
    CountingAlloc, Json, JsonTape, MAX_JSON_FLATTEN_DEPTH, MemoryClass, MemoryManager,
    QueryAllocScope, QueryAllocSnapshot, QueryAllocStats, Value, json_extract_bool,
    json_extract_f64, json_extract_i64, json_extract_index_i64, json_for_each_indexable,
    validate_json,
};

#[global_allocator]
static ALLOC: CountingAlloc<System> = CountingAlloc::new();

/// Measures heap allocations made strictly by the current thread via [`QueryAllocScope`],
/// isolating assertions from concurrent `libtest` harness allocations on other threads.
fn measure_thread_alloc<R>(f: impl FnOnce() -> R) -> (R, QueryAllocSnapshot) {
    let stats = Arc::new(QueryAllocStats::new());
    let scope = QueryAllocScope::enter(Arc::clone(&stats));
    let out = f();
    drop(scope);
    (out, stats.snapshot())
}

#[test]
fn streaming_json_validation_and_extraction_use_o_depth_heap() {
    // Build a ~120 KiB canonical JSON document with 4,000 keys plus a nested target object.
    let mut raw = String::with_capacity(140_000);
    raw.push('{');
    for i in 0..4_000u32 {
        if i > 0 {
            raw.push(',');
        }
        raw.push_str(&format!("\"k{i:04}\":{i}"));
    }
    raw.push_str(r#","target":{"active":true,"score":98.5,"val":777}}"#);
    let doc = Json::parse(&raw).expect("valid json");
    assert!(doc.as_str().len() > 50_000);

    // Warm up the thread-local QueryAllocScope slot once before taking strict zero-byte readings.
    let _ = measure_thread_alloc(|| {});

    // 1. `validate_json`: 0 heap bytes peak.
    let (_, snap) = measure_thread_alloc(|| validate_json(doc.as_str()).expect("valid"));
    assert_eq!(
        snap.peak_live_bytes, 0,
        "validate_json must allocate 0 heap bytes (got {})",
        snap.peak_live_bytes
    );

    // 2. Scalar path extractors (`i64`, `f64`, `bool`): 0 heap bytes peak on 50+ KiB doc.
    let (_, snap) = measure_thread_alloc(|| {
        assert_eq!(
            json_extract_i64(&doc, "$.target.val").expect("ok"),
            Value::Int64(777)
        );
        assert_eq!(
            json_extract_f64(&doc, "target.score").expect("ok"),
            Value::float(98.5)
        );
        assert_eq!(
            json_extract_bool(&doc, "target.active").expect("ok"),
            Value::Bool(true)
        );
    });
    assert_eq!(
        snap.peak_live_bytes, 0,
        "streaming scalar path extraction must allocate 0 heap bytes (got {})",
        snap.peak_live_bytes
    );

    // 3. Array index extraction (both positive and negative index): 0 heap bytes peak.
    let arr_raw = format!(
        "[{}]",
        (0..4_000u32)
            .map(|i| i.to_string())
            .collect::<Vec<_>>()
            .join(",")
    );
    let arr_doc = Json::parse(&arr_raw).expect("valid array");
    let (_, snap) = measure_thread_alloc(|| {
        assert_eq!(
            json_extract_index_i64(&arr_doc, 3_999).expect("ok"),
            Value::Int64(3_999)
        );
        assert_eq!(
            json_extract_index_i64(&arr_doc, -1).expect("ok"),
            Value::Int64(3_999)
        );
    });
    assert_eq!(
        snap.peak_live_bytes, 0,
        "streaming array index extraction must allocate 0 heap bytes (got {})",
        snap.peak_live_bytes
    );

    // 4. `json_for_each_indexable`: O(depth) scratch (< 1 KiB regardless of 50+ KiB doc size).
    let (events, snap) = measure_thread_alloc(|| {
        let mut events = 0usize;
        json_for_each_indexable(&doc, MAX_JSON_FLATTEN_DEPTH, |_| {
            events += 1;
        })
        .expect("ok");
        events
    });
    assert!(events > 4_000);
    assert!(
        snap.peak_live_bytes <= 1024,
        "streaming json_for_each_indexable must stay O(depth) <= 1 KiB (got {})",
        snap.peak_live_bytes
    );

    // 5. `JsonTape::parse_with_manager`: flat TrackedVec tape tracks 100% of live heap, compact
    //    vs DOM amplification, and releases 100% on drop.
    let mem = MemoryManager::new(64 << 20);
    let (tape, snap) = measure_thread_alloc(|| {
        JsonTape::parse_with_manager(doc.as_str(), Arc::clone(&mem), MemoryClass::Query)
            .expect("ok")
    });
    let actual_heap = snap.live_bytes as usize;
    let tracked = mem.used(MemoryClass::Query) as usize;
    assert_eq!(tracked, tape.allocated_bytes());
    assert_eq!(
        tracked, actual_heap,
        "JsonTape TrackedVec must account for 100% of its live heap"
    );
    assert!(
        actual_heap <= doc.as_str().len() * 3,
        "JsonTape heap ({actual_heap} B) should stay compact vs input ({} B)",
        doc.as_str().len()
    );
    drop(tape);
    assert_eq!(mem.used(MemoryClass::Query), 0);
}

#[test]
fn tracked_collections_exact_counting_alloc_and_determinism() {
    use rizzdb_core::{
        Error, MemoryShares, TrackedArc, TrackedHashMap, TrackedHashSet, TrackedString,
    };

    // Warm up TLS slot once.
    let _ = measure_thread_alloc(|| {});

    // 1. TrackedString: exact 0 B drift vs CountingAlloc.
    let mem = MemoryManager::with_shares(1 << 20, MemoryShares::unlimited().with_query(64 * 1024));
    let (s, snap) = measure_thread_alloc(|| {
        let mut s = TrackedString::try_with_capacity(128, Arc::clone(&mem), MemoryClass::Query)
            .expect("fit");
        for i in 0..40 {
            s.try_push_str("rizzdb-").expect("fit");
            if i % 5 == 0 {
                s.try_push('⚡').expect("fit");
            }
        }
        s
    });
    assert_eq!(snap.live_bytes as usize, s.allocated_bytes());
    assert_eq!(mem.used(MemoryClass::Query) as usize, s.allocated_bytes());
    drop(s);
    assert_eq!(mem.used(MemoryClass::Query), 0);

    // 2. TrackedHashMap: exact 0 B drift vs CountingAlloc + identical deterministic iteration order.
    let ((m1, m2), snap) = measure_thread_alloc(|| {
        let mut m1 = TrackedHashMap::<u64, u64>::new(Arc::clone(&mem), MemoryClass::Query);
        let mut m2 = TrackedHashMap::<u64, u64>::new(Arc::clone(&mem), MemoryClass::Query);
        for i in 0..500u64 {
            assert_eq!(
                m1.try_insert(i.wrapping_mul(2654435761), i).expect("fit"),
                None
            );
            assert_eq!(
                m2.try_insert(i.wrapping_mul(2654435761), i).expect("fit"),
                None
            );
        }
        (m1, m2)
    });
    let expected_map_bytes = m1.allocated_bytes() + m2.allocated_bytes();
    assert_eq!(
        snap.live_bytes as usize, expected_map_bytes,
        "TrackedHashMap ctrl+slots must match CountingAlloc to the exact byte"
    );
    assert_eq!(mem.used(MemoryClass::Query) as usize, expected_map_bytes);
    let seq1: Vec<(u64, u64)> = m1.iter().map(|(&k, &v)| (k, v)).collect();
    let seq2: Vec<(u64, u64)> = m2.iter().map(|(&k, &v)| (k, v)).collect();
    assert_eq!(
        seq1, seq2,
        "TrackedHashMap iteration order must be deterministic"
    );
    drop(m1);
    drop(m2);
    assert_eq!(mem.used(MemoryClass::Query), 0);

    // 3. TrackedHashSet: exact 0 B drift vs CountingAlloc.
    let (set, snap) = measure_thread_alloc(|| {
        let mut set = TrackedHashSet::<u64>::new(Arc::clone(&mem), MemoryClass::Query);
        for i in 0..300u64 {
            assert!(set.try_insert(i).expect("fit"));
        }
        set
    });
    assert_eq!(snap.live_bytes as usize, set.allocated_bytes());
    assert_eq!(mem.used(MemoryClass::Query) as usize, set.allocated_bytes());
    drop(set);
    assert_eq!(mem.used(MemoryClass::Query), 0);

    // 4. TrackedArc: exact 0 B drift vs CountingAlloc + OOM allocates 0 heap bytes.
    let (arc, snap) = measure_thread_alloc(|| {
        TrackedArc::try_new([42u64; 8], Arc::clone(&mem), MemoryClass::Query).expect("fit")
    });
    assert_eq!(
        snap.live_bytes as usize,
        arc.allocated_bytes(),
        "TrackedArc must match CountingAlloc ArcInner layout to the exact byte"
    );
    assert_eq!(mem.used(MemoryClass::Query) as usize, arc.allocated_bytes());
    drop(arc);
    assert_eq!(mem.used(MemoryClass::Query), 0);

    let tiny = MemoryManager::with_shares(1 << 20, MemoryShares::unlimited().with_query(8));
    let (res, snap) = measure_thread_alloc(|| {
        TrackedArc::try_new([1u64; 8], Arc::clone(&tiny), MemoryClass::Query)
    });
    assert!(matches!(res, Err(Error::MemoryBudgetExceeded { .. })));
    assert_eq!(
        snap.peak_live_bytes, 0,
        "rejected TrackedArc::try_new must allocate 0 heap bytes"
    );
    assert_eq!(tiny.used(MemoryClass::Query), 0);
}

#[test]
#[allow(clippy::disallowed_methods)] // leaf rizzdb-core test measuring latency and OS temp spill file without Vfs
fn arbitrator_three_way_handover_and_2x_ram_spill_under_hard_counting_alloc_cap() {
    use rizzdb_core::{DEFAULT_SLAB_BYTES, MemoryArbitrator, WorkSlab, default_work_reserve};
    use std::io::{Read, Seek, SeekFrom, Write};

    struct CapReset;
    impl Drop for CapReset {
        fn drop(&mut self) {
            ALLOC.set_cap(None);
        }
    }

    // 4 MiB physical slab budget; workload sorts 8 MiB (2x total RAM) alongside 1 MiB WriteBuffer.
    let budget: u64 = 4 << 20;
    let arb = MemoryArbitrator::with_release_delay(
        budget,
        DEFAULT_SLAB_BYTES,
        default_work_reserve(budget),
        0,
    );

    let _ = measure_thread_alloc(|| {});
    let baseline_live = ALLOC.live();
    // Hard process-wide ceiling strictly below the 8 MiB input dataset size.
    ALLOC.set_cap(Some(baseline_live + (budget as usize) + (2 << 20)));
    let _reset = CapReset;

    let (sorted_ok, snap) = measure_thread_alloc(|| {
        // 1. Idle cache fills >= 85% of budget (90% target = 28 x 128 KiB slabs = 3.5 MiB).
        let mut cache_slabs = Vec::with_capacity(32);
        while let Ok(s) = arb.try_claim_cache_slab() {
            cache_slabs.push(s);
        }
        assert!(
            arb.cache_used_bytes() * 100 >= budget * 85,
            "idle cache utilization {} / {} < 85%",
            arb.cache_used_bytes(),
            budget
        );

        // 2. Concurrent WriteBuffer burst (1 MiB = 8 slabs) forces immediate cache yield < 5 ms.
        let t0 = std::time::Instant::now();
        let _p_wb = arb.reserve_pressure(1 << 20);
        while arb.cache_used_bytes() > arb.cache_target_bytes() {
            let s = cache_slabs.pop().expect("cache slab to yield");
            arb.return_cache_slab(s);
        }
        drop(_p_wb);
        let mut wb_slabs: Vec<WorkSlab> = Vec::with_capacity(8);
        for _ in 0..8 {
            wb_slabs.push(arb.try_claim_write_buffer_slab().expect("wb slab"));
        }
        let handover = t0.elapsed();
        let max_handover = if cfg!(debug_assertions) {
            std::time::Duration::from_millis(500)
        } else {
            std::time::Duration::from_millis(5)
        };
        assert!(
            handover < max_handover,
            "WriteBuffer handover took {handover:?} (>= {max_handover:?})"
        );

        // 3. Query burst: sort 524,288 x 16 B rows = 8 MiB (2x budget) using <= 16 WorkSlabs (2 MiB)
        //    spilled across 4 sorted temp runs on disk, reusing yielded physical slabs.
        let _p_q = arb.reserve_pressure(2 << 20);
        while arb.cache_used_bytes() > arb.cache_target_bytes() {
            let s = cache_slabs.pop().expect("cache slab to yield for query");
            arb.return_cache_slab(s);
        }
        drop(_p_q);

        const ROW_BYTES: usize = 16;
        const ROWS_PER_SLAB: usize = DEFAULT_SLAB_BYTES / ROW_BYTES;
        const RUN_SLABS: usize = 16; // 2 MiB per sorted run
        const RUN_COUNT: usize = 4; // 8 MiB total = 2x total RAM
        const TOTAL_ROWS: usize = RUN_SLABS * ROWS_PER_SLAB * RUN_COUNT;

        let mut run_files: Vec<std::fs::File> = Vec::with_capacity(RUN_COUNT);
        let mut work_slabs: Vec<WorkSlab> = Vec::with_capacity(RUN_SLABS);
        for _ in 0..RUN_SLABS {
            work_slabs.push(arb.try_claim_work_slab().expect("query work slab"));
        }

        let tmp_dir = std::env::temp_dir().join(format!(
            "rizzdb-arb-spill-{}-{}",
            std::process::id(),
            ALLOC.live()
        ));
        std::fs::create_dir_all(&tmp_dir).expect("create temp spill dir");

        let mut seed: u64 = 0x9E37_79B9_7F4A_7C15;
        let mut expected_xor: u64 = 0;
        for run_idx in 0..RUN_COUNT {
            // Fill slabs with pseudo-random (key, val) rows, sort each slab in place, write run.
            let mut pairs: Vec<(u64, u64)> = Vec::with_capacity(ROWS_PER_SLAB);
            let path = tmp_dir.join(format!("run-{run_idx}.bin"));
            let mut file = std::fs::OpenOptions::new()
                .create(true)
                .truncate(true)
                .read(true)
                .write(true)
                .open(&path)
                .expect("open spill run");
            for slab in &mut work_slabs {
                pairs.clear();
                for _ in 0..ROWS_PER_SLAB {
                    seed ^= seed << 13;
                    seed ^= seed >> 7;
                    seed ^= seed << 17;
                    let k = seed;
                    let v = k.wrapping_mul(31) ^ 0xA5A5;
                    expected_xor ^= k ^ v;
                    pairs.push((k, v));
                }
                pairs.sort_unstable_by_key(|&(k, _)| k);
                let buf = slab.as_mut_slice();
                for (i, &(k, v)) in pairs.iter().enumerate() {
                    let off = i * ROW_BYTES;
                    buf[off..off + 8].copy_from_slice(&k.to_le_bytes());
                    buf[off + 8..off + 16].copy_from_slice(&v.to_le_bytes());
                }
                file.write_all(buf).expect("write spill slab");
            }
            file.seek(SeekFrom::Start(0)).expect("rewind spill run");
            run_files.push(file);
        }

        // Release 15 of 16 work slabs, keeping 1 WorkSlab as streaming read buffer to verify
        // every spilled slab's sort order and checksum without exceeding the hard cap.
        work_slabs.truncate(1);
        let io_buf = work_slabs[0].as_mut_slice();
        let mut read_rows = 0usize;
        let mut actual_xor: u64 = 0;
        for file in &mut run_files {
            for _ in 0..RUN_SLABS {
                file.read_exact(io_buf).expect("read spill slab");
                let mut prev_k = 0u64;
                for i in 0..ROWS_PER_SLAB {
                    let off = i * ROW_BYTES;
                    let k = u64::from_le_bytes(io_buf[off..off + 8].try_into().unwrap());
                    let v = u64::from_le_bytes(io_buf[off + 8..off + 16].try_into().unwrap());
                    assert!(i == 0 || k >= prev_k, "spilled slab not sorted");
                    prev_k = k;
                    actual_xor ^= k ^ v;
                    read_rows += 1;
                }
            }
        }
        assert_eq!(read_rows, TOTAL_ROWS);
        assert_eq!(actual_xor, expected_xor);

        drop(run_files);
        let _ = std::fs::remove_dir_all(&tmp_dir);
        drop(work_slabs);
        drop(wb_slabs);
        for s in cache_slabs {
            arb.return_cache_slab(s);
        }
        arb.trim_free_list();
        true
    });

    assert!(sorted_ok);
    assert!(
        snap.peak_live_bytes <= budget + (512 << 10),
        "thread peak heap {} exceeded 4 MiB + 512 KiB during 8 MiB (2x RAM) spill",
        snap.peak_live_bytes
    );
    let final_snap = arb.snapshot();
    assert_eq!(final_snap.total_used_bytes, 0);
    assert_eq!(final_snap.free_list_slabs, 0);
    assert!(
        final_snap.slabs_allocated_from_os <= budget / (DEFAULT_SLAB_BYTES as u64),
        "total OS slabs {} exceeded budget/slab_bytes ({})",
        final_snap.slabs_allocated_from_os,
        budget / (DEFAULT_SLAB_BYTES as u64)
    );
    assert!(
        final_snap.slabs_reused_from_freelist >= 20,
        "expected >= 20 slab reuses from free-list, got {}",
        final_snap.slabs_reused_from_freelist
    );
}
