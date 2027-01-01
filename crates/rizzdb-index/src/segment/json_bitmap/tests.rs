use super::*;
use rizzdb_core::Error;
use rizzdb_core::ctx::{Resources, Unmetered};
use rizzdb_log::SimVfs;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering as AtomicOrdering};

const UNMETERED: Unmetered = Unmetered { micros: 0 };

struct TestResources {
    budget: usize,
    used: AtomicUsize,
    cancelled: AtomicBool,
}

impl TestResources {
    fn with_budget(budget: usize) -> Self {
        Self {
            budget,
            used: AtomicUsize::new(0),
            cancelled: AtomicBool::new(false),
        }
    }

    fn cancelled() -> Self {
        Self {
            budget: usize::MAX,
            used: AtomicUsize::new(0),
            cancelled: AtomicBool::new(true),
        }
    }
}

impl Resources for TestResources {
    fn check_cancel(&self) -> Result<()> {
        if self.cancelled.load(AtomicOrdering::Relaxed) {
            Err(Error::cancelled(rizzdb_core::CancelKind::UserRequest))
        } else {
            Ok(())
        }
    }

    fn reserve(&self, bytes: usize) -> Result<()> {
        self.check_cancel()?;
        let prev = self.used.fetch_add(bytes, AtomicOrdering::Relaxed);
        let next = prev.saturating_add(bytes);
        if next > self.budget {
            self.used.fetch_sub(bytes, AtomicOrdering::Relaxed);
            return Err(Error::MemoryBudgetExceeded {
                used: next,
                budget: self.budget,
            });
        }
        Ok(())
    }

    fn release(&self, bytes: usize) {
        self.used.fetch_sub(bytes, AtomicOrdering::Relaxed);
    }

    fn statement_micros(&self) -> i64 {
        0
    }
    fn time_zone(&self) -> &rizzdb_core::TimeZone {
        &rizzdb_core::TimeZone::UTC
    }
    fn is_read_only(&self) -> bool {
        false
    }
    fn enum_def(
        &self,
        _id: rizzdb_core::EnumTypeId,
    ) -> Option<std::sync::Arc<rizzdb_core::EnumDef>> {
        None
    }
    fn random_u64(&self) -> u64 {
        rizzdb_core::ctx::default_random_u64()
    }
    fn hash_seed(&self) -> (u64, u64) {
        (0, 0)
    }
}

#[test]
fn json_segment_unlimited_paths_64bit_rows_flush_merge_and_eval() {
    let vfs = SimVfs::new(42);
    let mem = MemoryManager::unlimited();
    let index = IndexId::new(7);
    let table = TableId::new(1);
    let col = ColumnId::new(2);

    // Insert > 300 distinct paths (above legacy 256-path cap) and 64-bit RowIds (> u32::MAX).
    let mut d0 = JsonBitmapDelta::empty();
    let hi_base = (u64::from(u32::MAX)) + 100;
    for i in 0..320u64 {
        let rid = hi_base + i;
        let doc = Json::parse(&format!(
            r#"{{"p{i:03}":"v{i}","shared":"{}","num":{},"nested":{{"k":{}}}}}"#,
            if i % 2 == 0 { "even" } else { "odd" },
            i,
            i % 5
        ))
        .expect("json");
        d0.apply_row_change(
            Timestamp::new(1),
            &JsonRowChange {
                row_id: rid,
                old: None,
                new: Some(PreparedJsonKeySet::from_json(Some(&doc))),
            },
        );
    }

    let base_ref = flush_json_delta_to_segment(
        &vfs,
        FileId(1),
        index,
        table,
        col,
        &d0,
        true,
        Timestamp::ZERO,
        Timestamp::ZERO,
    )
    .expect("flush base");
    let expect_base = JsonSegmentExpect {
        index,
        table,
        column: col,
        is_base: true,
    };
    let base_reader = Arc::new(
        JsonBitmapSegmentReader::open_uncached(&vfs, &base_ref, &expect_base, Arc::clone(&mem))
            .expect("open base"),
    );
    assert!(
        base_reader.meta().path_count >= 323,
        "must track >256 paths without cap, got {}",
        base_reader.meta().path_count
    );

    // Apply delta 1: update row hi_base+0 and delete row hi_base+1, plus unchanged no-op on hi_base+2.
    let mut d1 = JsonBitmapDelta::empty();
    let old0 =
        Json::parse(r#"{"p000":"v0","shared":"even","num":0,"nested":{"k":0}}"#).expect("json");
    let new0 = Json::parse(r#"{"p000":"v0_new","shared":"odd","num":999,"nested":{"k":4}}"#)
        .expect("json");
    assert!(d1.apply_row_change(
        Timestamp::new(2),
        &JsonRowChange {
            row_id: hi_base,
            old: Some(PreparedJsonKeySet::from_json(Some(&old0))),
            new: Some(PreparedJsonKeySet::from_json(Some(&new0))),
        },
    ));
    let old1 =
        Json::parse(r#"{"p001":"v1","shared":"odd","num":1,"nested":{"k":1}}"#).expect("json");
    assert!(d1.apply_row_change(
        Timestamp::new(2),
        &JsonRowChange {
            row_id: hi_base + 1,
            old: Some(PreparedJsonKeySet::from_json(Some(&old1))),
            new: None,
        },
    ));
    let same2 =
        Json::parse(r#"{"p002":"v2","shared":"even","num":2,"nested":{"k":2}}"#).expect("json");
    assert!(
        !d1.apply_row_change(
            Timestamp::new(2),
            &JsonRowChange {
                row_id: hi_base + 2,
                old: Some(PreparedJsonKeySet::from_json(Some(&same2))),
                new: Some(PreparedJsonKeySet::from_json(Some(&same2))),
            },
        ),
        "unchanged JSON must be a no-op"
    );

    let d1_ref = flush_json_delta_to_segment(
        &vfs,
        FileId(2),
        index,
        table,
        col,
        &d1,
        false,
        Timestamp::ZERO,
        Timestamp::ZERO,
    )
    .expect("flush delta");
    let expect_delta = JsonSegmentExpect {
        index,
        table,
        column: col,
        is_base: false,
    };
    let d1_reader = Arc::new(
        JsonBitmapSegmentReader::open_uncached(&vfs, &d1_ref, &expect_delta, Arc::clone(&mem))
            .expect("open delta"),
    );

    let snap = JsonBitmapSnapshot {
        index,
        table,
        column: col,
        base: Some(Arc::clone(&base_reader)),
        deltas: vec![Arc::clone(&d1_reader)],
        frozen: Vec::new(),
        active: JsonBitmapDelta::empty(),
        lower: Timestamp::ZERO,
        upper: Timestamp::new(2),
    };

    assert_eq!(snap.live_rows_at_upper().len(), 319);
    assert!(snap.dirty_after(Timestamp::new(2)).is_empty());
    let dirty_at_1 = snap.dirty_after(Timestamp::new(1));
    assert!(dirty_at_1.contains(hi_base));
    assert!(dirty_at_1.contains(hi_base + 1));
    assert!(!dirty_at_1.contains(hi_base + 2));

    // Verify path > 256 (`p310`) is exact with zero overflow!
    let (hits_310, unc_310) = snap
        .match_values("p310", &[Value::text("v310")], &UNMETERED)
        .expect("match p310");
    assert_eq!(hits_310.len(), 1);
    assert!(hits_310.contains(hi_base + 310));
    assert!(unc_310.is_empty());

    // Verify update cancelled old value and added new value, and float->i64 coercion works.
    let (hits_f, _) = snap
        .match_values("num", &[Value::float(999.0)], &UNMETERED)
        .expect("match float 999.0");
    assert!(hits_f.contains(hi_base));
    assert_eq!(hits_f.len(), 1);

    // Verify signed i64 facet counts on `shared` across base + delta.
    let live = snap.live_rows_at_upper();
    let dense = DenseCandidates::new(&live);
    let counts = snap
        .clean_path_counts("shared", &dense, &UNMETERED)
        .expect("counts");
    assert_eq!(counts.get(&Value::text("even")), Some(&159));
    assert_eq!(counts.get(&Value::text("odd")), Some(&160));

    // Merge base + delta into new base and verify identical answers + pruned dirty set.
    let merged_ref = merge_json_bitmap_segments(
        &vfs,
        FileId(3),
        index,
        table,
        col,
        Some(&base_reader),
        &[d1_reader],
        true,
        Timestamp::new(2),
    )
    .expect("merge into base");
    let merged_reader = Arc::new(
        JsonBitmapSegmentReader::open_uncached(&vfs, &merged_ref, &expect_base, mem)
            .expect("open merged"),
    );
    assert!(merged_reader.meta().dirty_by_ts.is_empty());
    let merged_snap = JsonBitmapSnapshot {
        index,
        table,
        column: col,
        base: Some(merged_reader),
        deltas: Vec::new(),
        frozen: Vec::new(),
        active: JsonBitmapDelta::empty(),
        lower: Timestamp::new(2),
        upper: Timestamp::new(2),
    };
    assert_eq!(merged_snap.live_rows_at_upper(), live);
    let merged_counts = merged_snap
        .clean_path_counts("shared", &dense, &UNMETERED)
        .expect("merged counts");
    assert_eq!(merged_counts, counts);
}

#[test]
fn json_snapshot_enforces_resources_budget_and_cancellation() {
    let vfs = SimVfs::new(99);
    let mem = MemoryManager::unlimited();
    let index = IndexId::new(11);
    let table = TableId::new(2);
    let col = ColumnId::new(3);

    let mut d0 = JsonBitmapDelta::empty();
    for i in 0..200u64 {
        let doc = Json::parse(&format!(r#"{{"num":{i},"tag":"tag_{i:04}"}}"#)).expect("json");
        d0.apply_row_change(
            Timestamp::new(1),
            &JsonRowChange {
                row_id: i,
                old: None,
                new: Some(PreparedJsonKeySet::from_json(Some(&doc))),
            },
        );
    }
    let base_ref = flush_json_delta_to_segment(
        &vfs,
        FileId(10),
        index,
        table,
        col,
        &d0,
        true,
        Timestamp::ZERO,
        Timestamp::ZERO,
    )
    .expect("flush base");
    let expect_base = JsonSegmentExpect {
        index,
        table,
        column: col,
        is_base: true,
    };
    // A tiny MemoryManager must reject roaring deserialization during segment open.
    let tiny_mem = MemoryManager::new(16);
    assert!(matches!(
        JsonBitmapSegmentReader::open_uncached(&vfs, &base_ref, &expect_base, tiny_mem),
        Err(Error::MemoryBudgetExceeded { .. })
    ));

    let base_reader = Arc::new(
        JsonBitmapSegmentReader::open_uncached(&vfs, &base_ref, &expect_base, mem)
            .expect("open base"),
    );
    let mut active = JsonBitmapDelta::empty();
    let extra_doc = Json::parse(r#"{"num":201,"tag":"tag_0201"}"#).expect("json");
    active.apply_row_change(
        Timestamp::new(2),
        &JsonRowChange {
            row_id: 201,
            old: None,
            new: Some(PreparedJsonKeySet::from_json(Some(&extra_doc))),
        },
    );
    let snap = JsonBitmapSnapshot {
        index,
        table,
        column: col,
        base: Some(base_reader),
        deltas: Vec::new(),
        frozen: Vec::new(),
        active,
        lower: Timestamp::ZERO,
        upper: Timestamp::new(2),
    };
    let live = snap.live_rows_at_upper();
    let dense = DenseCandidates::new(&live);
    let full_range = ValueRange {
        column: col,
        lower: Bound::Included(Value::Int64(0)),
        upper: Bound::Included(Value::Int64(300)),
    };

    // Tight per-statement budget must reject both match_range and clean_path_counts cleanly.
    let tight = TestResources::with_budget(512);
    assert!(matches!(
        snap.match_range("num", DataType::Int64, &full_range, &tight),
        Err(Error::MemoryBudgetExceeded { .. })
    ));
    assert_eq!(tight.used.load(AtomicOrdering::Relaxed), 0);
    assert!(matches!(
        snap.clean_path_counts("tag", &dense, &tight),
        Err(Error::MemoryBudgetExceeded { .. })
    ));
    assert_eq!(tight.used.load(AtomicOrdering::Relaxed), 0);

    // Cancelled resources must abort match_values, match_range, and clean_path_counts.
    let cancelled = TestResources::cancelled();
    assert!(matches!(
        snap.match_values("num", &[Value::Int64(5)], &cancelled),
        Err(Error::QueryCancelled { .. })
    ));
    assert!(matches!(
        snap.match_range("num", DataType::Int64, &full_range, &cancelled),
        Err(Error::QueryCancelled { .. })
    ));
    assert!(matches!(
        snap.clean_path_counts("tag", &dense, &cancelled),
        Err(Error::QueryCancelled { .. })
    ));
}

#[test]
fn json_delta_apply_key_signed_prunes_empty_tombstones() {
    let mut delta = JsonBitmapDelta::empty();
    // Insert row 1 with an initial value, then update it 150 times across distinct scalar keys.
    let mut prev =
        PreparedJsonKeySet::from_json(Some(&Json::parse(r#"{"k":"val_0"}"#).expect("json")));
    delta.apply_row_change(
        Timestamp::new(1),
        &JsonRowChange {
            row_id: 1,
            old: None,
            new: Some(prev.clone()),
        },
    );
    for i in 1..=150u64 {
        let next = PreparedJsonKeySet::from_json(Some(
            &Json::parse(&format!(r#"{{"k":"val_{i:04}_padding_text"}}"#)).expect("json"),
        ));
        delta.apply_row_change(
            Timestamp::new(1),
            &JsonRowChange {
                row_id: 1,
                old: Some(prev),
                new: Some(next.clone()),
            },
        );
        prev = next;
    }
    // Every cancelled key must be removed from `add` (zero empty PBitmap tombstones) and
    // `approx_bytes` must stay proportional to the single live key, not 150 leaked keys.
    assert_eq!(delta.add.len(), 1, "cancelled keys must be pruned from add");
    assert!(
        delta.del.is_empty(),
        "self-cancelled deletes must be pruned from del"
    );
    for (_, bm) in delta.add.iter() {
        assert!(!bm.is_empty());
    }
    assert!(
        delta.approx_bytes() < 512,
        "approx_bytes {} should reflect 1 live key, not leaked tombstones",
        delta.approx_bytes()
    );
}
