//! `CountingAlloc` calibration oracle for `TrackedRoaring` (`ADR-0113`).
//!
//! Measures exact live heap bytes allocated by `roaring::RoaringBitmap` across sparse-array,
//! run, dense-bitmap, and mixed container shapes (both incrementally inserted and deserialized),
//! verifying that `TrackedRoaring` tracks actual live heap within `[0.80x, 1.35x]`, rejects
//! over-budget deserialization before allocating, and releases 100% on `Drop`.

use std::alloc::System;
use std::sync::Arc;

use rizzdb_core::{CountingAlloc, Error, MemoryClass, MemoryManager};
use rizzdb_index::{
    RoaringBitmap, TrackedRoaring, roaring_heap_bytes, validate_and_deserialize_roaring_metered,
};

#[global_allocator]
static ALLOC: CountingAlloc<System> = CountingAlloc::new();

fn measure_live_heap<T>(build: impl FnOnce() -> T) -> (T, u64) {
    let before = ALLOC.live() as u64;
    let val = build();
    let after = ALLOC.live() as u64;
    (val, after.saturating_sub(before))
}

fn assert_calibrated(label: &str, est: u64, actual: u64) {
    assert!(actual > 0, "{label}: expected non-zero live heap");
    let ratio = est as f64 / actual as f64;
    eprintln!("roaring calibration [{label}]: est={est} actual={actual} ratio={ratio:.3}x");
    assert!(
        (0.80..=1.35).contains(&ratio),
        "roaring calibration [{label}] out of [0.80x, 1.35x]: est={est} actual={actual} ratio={ratio:.3}x"
    );
}

fn check_shape(label: &str, build_raw: impl Fn() -> RoaringBitmap) {
    // 1. Incrementally constructed bitmap.
    let (bm, actual_live) = measure_live_heap(&build_raw);
    let est = roaring_heap_bytes(&bm);
    assert_calibrated(&format!("{label}/live"), est, actual_live);

    // 2. Deserialized via `validate_and_deserialize_roaring_metered` (excluding `MemoryGuard` overhead).
    let mut ser = Vec::new();
    bm.serialize_into(&mut ser).expect("ok");
    drop(bm);

    let mem = MemoryManager::new(64 << 20);
    let (tracked, actual_deser) = measure_live_heap(|| {
        validate_and_deserialize_roaring_metered(&ser, Arc::clone(&mem), MemoryClass::IndexDelta)
            .expect("ok")
    });
    let charged = tracked.charged_bytes();
    assert_eq!(mem.used(MemoryClass::IndexDelta), charged);
    assert_calibrated(&format!("{label}/deserialized"), charged, actual_deser);

    drop(tracked);
    assert_eq!(
        mem.used(MemoryClass::IndexDelta),
        0,
        "{label}: dropping TrackedRoaring must release 100% of tracked bytes"
    );
}

#[test]
fn roaring_calibration_covers_sparse_run_dense_and_mixed_shapes() {
    // Sparse-array: 1 element per container across 512 containers (classic worst-case where
    // `serialized_size()` undercounts live heap by ~5-10x).
    check_shape("sparse_1x512", || {
        let mut bm = RoaringBitmap::new();
        for c in 0u32..512 {
            bm.insert(c << 16);
        }
        bm
    });

    // Sparse-array: 32 elements per container across 256 containers.
    check_shape("sparse_32x256", || {
        let mut bm = RoaringBitmap::new();
        for c in 0u32..256 {
            for k in 0u32..32 {
                bm.insert((c << 16) | (k * 17));
            }
        }
        bm
    });

    // Medium array: 1000 elements per container across 64 containers.
    check_shape("array_1000x64", || {
        let mut bm = RoaringBitmap::new();
        for c in 0u32..64 {
            for k in 0u32..1000 {
                bm.insert((c << 16) | (k * 3));
            }
        }
        bm
    });

    // Contiguous ranges (encoded as dense bitset / array in roaring 0.10, and portable run
    // container bytes tested below).
    check_shape("range_5000x64", || {
        let mut bm = RoaringBitmap::new();
        for c in 0u32..64 {
            let base = c << 16;
            bm.insert_range(base..(base + 5_000));
        }
        bm
    });

    // Portable Roaring run-container format (cookie 12347): 64 containers each with 1 run of
    // length 5000 (card = 5000 -> roaring decodes run containers into bitmap/array stores).
    {
        let ser = build_portable_run_roaring(64, &[(0, 4999)]);
        let mem = MemoryManager::new(64 << 20);
        let (tracked, actual_deser) = measure_live_heap(|| {
            validate_and_deserialize_roaring_metered(
                &ser,
                Arc::clone(&mem),
                MemoryClass::IndexDelta,
            )
            .expect("ok")
        });
        assert_eq!(tracked.len(), 64 * 5000);
        assert_eq!(mem.used(MemoryClass::IndexDelta), tracked.charged_bytes());
        assert_calibrated(
            "portable_run_dense_64",
            tracked.charged_bytes(),
            actual_deser,
        );
        drop(tracked);
        assert_eq!(mem.used(MemoryClass::IndexDelta), 0);
    }

    // Portable Roaring run-container format (cookie 12347): 256 sparse run containers each with
    // 1 short run of length 16 (card = 16 -> roaring decodes into array containers).
    {
        let ser = build_portable_run_roaring(256, &[(10, 15)]);
        let mem = MemoryManager::new(64 << 20);
        let (tracked, actual_deser) = measure_live_heap(|| {
            validate_and_deserialize_roaring_metered(
                &ser,
                Arc::clone(&mem),
                MemoryClass::IndexDelta,
            )
            .expect("ok")
        });
        assert_eq!(tracked.len(), 256 * 16);
        assert_eq!(mem.used(MemoryClass::IndexDelta), tracked.charged_bytes());
        assert_calibrated(
            "portable_run_sparse_256",
            tracked.charged_bytes(),
            actual_deser,
        );
        drop(tracked);
        assert_eq!(mem.used(MemoryClass::IndexDelta), 0);
    }

    // Non-power-of-two container count (300 containers, 16 elements each -> Vec<Container> live
    // capacity rounds up to 512 while deserialized capacity is exact 300).
    check_shape("sparse_16x300_non_pow2", || {
        let mut bm = RoaringBitmap::new();
        for c in 0u32..300 {
            for k in 0u32..16 {
                bm.insert((c << 16) | (k * 13));
            }
        }
        bm
    });

    // Dense bitset containers: 10,000 alternating bits per container across 32 containers.
    check_shape("dense_bitset_32", || {
        let mut bm = RoaringBitmap::new();
        for c in 0u32..32 {
            let base = c << 16;
            for k in 0u32..10_000 {
                bm.insert(base | (k * 2));
            }
        }
        bm
    });

    // Mixed: sparse + range + dense containers in one bitmap.
    check_shape("mixed_all_three", || {
        let mut bm = RoaringBitmap::new();
        for c in 0u32..128 {
            bm.insert(c << 16);
        }
        for c in 128u32..192 {
            let base = c << 16;
            bm.insert_range(base..(base + 8_000));
        }
        for c in 192u32..208 {
            let base = c << 16;
            for k in 0u32..8_000 {
                bm.insert(base | (k * 2));
            }
        }
        bm
    });
}

fn build_portable_run_roaring(n_containers: usize, runs: &[(u16, u16)]) -> Vec<u8> {
    assert!(n_containers >= 4);
    let card_minus_1: u16 = runs
        .iter()
        .map(|&(_, len)| u32::from(len) + 1)
        .sum::<u32>()
        .checked_sub(1)
        .expect("ok") as u16;
    let cookie: u32 = 12_347 | (((n_containers as u32) - 1) << 16);
    let mut out = Vec::new();
    out.extend_from_slice(&cookie.to_le_bytes());
    let run_bitmap_bytes = n_containers.div_ceil(8);
    let mut run_bits = vec![0u8; run_bitmap_bytes];
    for i in 0..n_containers {
        run_bits[i / 8] |= 1 << (i % 8);
    }
    out.extend_from_slice(&run_bits);
    for c in 0..n_containers {
        out.extend_from_slice(&(c as u16).to_le_bytes());
        out.extend_from_slice(&card_minus_1.to_le_bytes());
    }
    let data_start = out.len() + n_containers * 4;
    let per_container_len = 2 + runs.len() * 4;
    for c in 0..n_containers {
        let off = (data_start + c * per_container_len) as u32;
        out.extend_from_slice(&off.to_le_bytes());
    }
    for _ in 0..n_containers {
        out.extend_from_slice(&(runs.len() as u16).to_le_bytes());
        for &(start, len) in runs {
            out.extend_from_slice(&start.to_le_bytes());
            out.extend_from_slice(&len.to_le_bytes());
        }
    }
    out
}

#[test]
fn tracked_roaring_enforces_pre_deserialization_budget_and_mutation_rollback() {
    // Build a 16-container dense bitmap (~128 KiB live heap).
    let mut raw = RoaringBitmap::new();
    for c in 0u32..16 {
        let base = c << 16;
        for k in 0u32..6_000 {
            raw.insert(base | (k * 2));
        }
    }
    let mut ser = Vec::new();
    raw.serialize_into(&mut ser).expect("ok");

    // Tight MemoryManager whose IndexDelta share (~32 KiB on 256 KiB total) rejects before decoding.
    let tight = MemoryManager::new(256 * 1024);
    let live_before = ALLOC.live();
    let err =
        validate_and_deserialize_roaring_metered(&ser, Arc::clone(&tight), MemoryClass::IndexDelta)
            .unwrap_err();
    assert!(matches!(err, Error::MemoryBudgetExceeded { .. }), "{err:?}");
    assert_eq!(tight.used(MemoryClass::IndexDelta), 0);
    assert_eq!(
        ALLOC.live(),
        live_before,
        "pre-reservation rejection must not retain decoded containers"
    );

    // Under `roaring 0.12`, compact single-run containers stay `Store::Run` (~896 B total), so
    // they decode cleanly without false `MemoryBudgetExceeded`, whereas an adversarial many-run
    // payload (4 containers × 2,048 disjoint runs = 64 KiB peak > 32 KiB share) must be rejected
    // before `deserialize_from` allocates.
    let compact_runs = build_portable_run_roaring(16, &[(0, 65_535)]);
    assert!(
        compact_runs.len() < 512,
        "compact run payload should be tiny on wire"
    );
    let decoded_compact = validate_and_deserialize_roaring_metered(
        &compact_runs,
        Arc::clone(&tight),
        MemoryClass::IndexDelta,
    )
    .expect("roaring 0.12 compact run containers fit well inside 32 KiB");
    assert_eq!(decoded_compact.len(), 16 * 65_536);
    assert!(tight.used(MemoryClass::IndexDelta) < 2_048);
    drop(decoded_compact);
    assert_eq!(tight.used(MemoryClass::IndexDelta), 0);

    let many_runs: Vec<(u16, u16)> = (0u16..2_048).map(|i| (i * 2, 0)).collect();
    let run_bomb = build_portable_run_roaring(4, &many_runs);
    let live_before_bomb = ALLOC.live();
    let bomb_err = validate_and_deserialize_roaring_metered(
        &run_bomb,
        Arc::clone(&tight),
        MemoryClass::IndexDelta,
    )
    .unwrap_err();
    assert!(
        matches!(bomb_err, Error::MemoryBudgetExceeded { .. }),
        "{bomb_err:?}"
    );
    assert_eq!(tight.used(MemoryClass::IndexDelta), 0);
    assert_eq!(ALLOC.live(), live_before_bomb);

    // Mutating TrackedRoaring rolls back on budget breach and releases everything on clear/drop.
    let mem = MemoryManager::new(1 << 20);
    let mut tracked = TrackedRoaring::new(Arc::clone(&mem), MemoryClass::IndexDelta);
    let mut inserted = 0u32;
    let mut saw_oom = false;
    for c in 0u32..10_000 {
        match tracked.try_insert(c << 16) {
            Ok(true) => inserted += 1,
            Ok(false) => {}
            Err(Error::MemoryBudgetExceeded { .. }) => {
                saw_oom = true;
                break;
            }
            Err(e) => panic!("unexpected error: {e:?}"),
        }
    }
    assert!(
        saw_oom,
        "expected budget limit on unbounded container growth"
    );
    assert_eq!(tracked.len(), u64::from(inserted));
    assert_eq!(mem.used(MemoryClass::IndexDelta), tracked.charged_bytes());
    tracked.clear();
    assert_eq!(tracked.charged_bytes(), 0);
    assert_eq!(mem.used(MemoryClass::IndexDelta), 0);

    // `try_insert_range` must roll back newly added bits while preserving pre-existing
    // overlapping bits when `try_resize` refuses the growth.
    let mut range_tracked = TrackedRoaring::new(Arc::clone(&tight), MemoryClass::IndexDelta);
    assert!(range_tracked.try_insert(10).unwrap());
    assert!(range_tracked.try_insert(20).unwrap());
    let charged_before = range_tracked.charged_bytes();
    let range_err = range_tracked
        .try_insert_range(0..(1024 * 65_536))
        .unwrap_err();
    assert!(
        matches!(range_err, Error::MemoryBudgetExceeded { .. }),
        "{range_err:?}"
    );
    assert_eq!(range_tracked.len(), 2, "only pre-existing bits must remain");
    assert!(range_tracked.contains(10));
    assert!(range_tracked.contains(20));
    assert!(!range_tracked.contains(15));
    assert_eq!(range_tracked.charged_bytes(), charged_before);
    assert_eq!(tight.used(MemoryClass::IndexDelta), charged_before);
    drop(range_tracked);
    assert_eq!(tight.used(MemoryClass::IndexDelta), 0);
}
