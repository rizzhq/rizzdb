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
