//! Unit and property tests for segmented bitmap indexes (`ADR-0083`).

use rizzdb_core::FxMap;
use std::any::Any;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use proptest::prelude::*;
use rizzdb_core::{
    BitmapColumn, ColumnId, DataType, IndexDef, IndexId, IndexKind, TableId, Timestamp, Value,
};
use rizzdb_log::files::{FileId, FileKind, file_name};
use rizzdb_log::{SimVfs, Vfs};

use crate::pbitmap::{Candidates, DenseCandidates};
use crate::segment::bitmap::{BitmapSegmentExpect, BitmapSegmentReader, Polarity, PositionHeader};
use crate::segment::cache::{NoopSegmentCache, SegmentCache};
use crate::segment::delta::{BitmapDelta, BitmapRowChange};
use crate::segment::eval::BitmapSnapshot;
use crate::segment::merge::{MergePlan, flush_delta_to_segment, merge_bitmap_segments, plan_merge};

fn test_index_def() -> (IndexDef, Vec<PositionHeader>) {
    let def = IndexDef {
        id: IndexId::new(10),
        table: TableId::new(1),
        name: "idx_cat_brand".to_owned(),
        kind: IndexKind::Bitmap {
            columns: vec![
                BitmapColumn {
                    column: ColumnId::new(1),
                    bands: None,
                },
                BitmapColumn {
                    column: ColumnId::new(2),
                    bands: None,
                },
            ],
        },
    };
    let positions = vec![
        PositionHeader {
            column: ColumnId::new(1),
            data_type: DataType::Int64,
            bands: None,
        },
        PositionHeader {
            column: ColumnId::new(2),
            data_type: DataType::Text,
            bands: None,
        },
    ];
    (def, positions)
}

type CacheEntries = FxMap<(FileId, u64, u32), Arc<dyn Any + Send + Sync>>;

#[derive(Debug, Default)]
struct CountingCache {
    map: Mutex<CacheEntries>,
    hits: Mutex<u64>,
    misses: Mutex<u64>,
    evictions: Mutex<u64>,
}

impl SegmentCache for CountingCache {
    fn get_any(&self, file: FileId, offset: u64, part: u32) -> Option<Arc<dyn Any + Send + Sync>> {
        let found = self
            .map
            .lock()
            .expect("lock")
            .get(&(file, offset, part))
            .cloned();
        if found.is_some() {
            *self.hits.lock().expect("lock") += 1;
        } else {
            *self.misses.lock().expect("lock") += 1;
        }
        found
    }

    fn insert_any(
        &self,
        file: FileId,
        offset: u64,
        part: u32,
        value: Arc<dyn Any + Send + Sync>,
        _charge: u64,
    ) {
        self.map
            .lock()
            .expect("lock")
            .insert((file, offset, part), value);
    }

    fn evict_file(&self, file: FileId, keys: &[(u64, u32)]) {
        let mut m = self.map.lock().expect("lock");
        let mut ev = self.evictions.lock().expect("lock");
        for &(off, part) in keys {
            if m.remove(&(file, off, part)).is_some() {
                *ev += 1;
            }
        }
    }

    fn evict_all_of_file(&self, file: FileId) {
        let mut m = self.map.lock().expect("lock");
        let before = m.len();
        m.retain(|&(f, _, _), _| f != file);
        let removed = before - m.len();
        if removed > 0 {
            *self.evictions.lock().expect("lock") += removed as u64;
        }
    }

    fn memory(&self) -> Arc<rizzdb_core::MemoryManager> {
        rizzdb_core::MemoryManager::unlimited()
    }
}

#[test]
fn delta_abelian_cancellation_and_no_dirty_on_noop() {
    let mut d = BitmapDelta::empty(2);

    // Insert row 1: (10, "a") at ts 1.
    d.apply_batch(
        Timestamp::new(1),
        &[BitmapRowChange {
            row_seq: 1,
            old_codes: None,
            new_codes: Some(vec![Value::Int64(10), Value::Text("a".into())]),
        }],
    );
    assert!(
        d.positions[0]
            .add
            .get(&Value::Int64(10))
            .unwrap()
            .contains(1)
    );
    assert!(d.positions[0].del.is_empty());
    assert!(d.live_ins.contains(1));

    // Update row 1 pos 0 unchanged (10 -> 10), pos 1 changed ("a" -> "b") at ts 2.
    d.apply_batch(
        Timestamp::new(2),
        &[BitmapRowChange {
            row_seq: 1,
            old_codes: Some(vec![Value::Int64(10), Value::Text("a".into())]),
            new_codes: Some(vec![Value::Int64(10), Value::Text("b".into())]),
        }],
    );
    // Pos 0 had no change at ts 2 -> no dirty bit at ts 2!
    assert!(d.positions[0].dirty_by_ts.get(&Timestamp::new(2)).is_none());
    // Pos 1 canceled add["a"] and inserted add["b"], no del["a"].
    assert!(d.positions[1].add.get(&Value::Text("a".into())).is_none());
    assert!(d.positions[1].del.is_empty());
    assert!(
        d.positions[1]
            .add
            .get(&Value::Text("b".into()))
            .unwrap()
            .contains(1)
    );
    assert!(
        d.positions[1]
            .dirty_by_ts
            .get(&Timestamp::new(2))
            .unwrap()
            .contains(1)
    );

    // Update pre-existing base row 99: (10, "a") -> (20, "a") at ts 3, then back to (10, "a") at ts 4.
    d.apply_batch(
        Timestamp::new(3),
        &[BitmapRowChange {
            row_seq: 99,
            old_codes: Some(vec![Value::Int64(10), Value::Text("a".into())]),
            new_codes: Some(vec![Value::Int64(20), Value::Text("a".into())]),
        }],
    );
    assert!(
        d.positions[0]
            .del
            .get(&Value::Int64(10))
            .unwrap()
            .contains(99)
    );
    assert!(
        d.positions[0]
            .add
            .get(&Value::Int64(20))
            .unwrap()
            .contains(99)
    );

    d.apply_batch(
        Timestamp::new(4),
        &[BitmapRowChange {
            row_seq: 99,
            old_codes: Some(vec![Value::Int64(20), Value::Text("a".into())]),
            new_codes: Some(vec![Value::Int64(10), Value::Text("a".into())]),
        }],
    );
    // Completely canceled out in both add and del!
    assert!(d.positions[0].del.get(&Value::Int64(10)).is_none());
    assert!(d.positions[0].add.get(&Value::Int64(20)).is_none());
    // Dirty bits still exist at ts 3 and ts 4 for historical snapshots.
    assert!(
        d.positions[0]
            .dirty_by_ts
            .get(&Timestamp::new(3))
            .unwrap()
            .contains(99)
    );
    assert!(
        d.positions[0]
            .dirty_by_ts
            .get(&Timestamp::new(4))
            .unwrap()
            .contains(99)
    );
}

#[test]
fn segment_cache_eviction_and_corruption_rejection() {
    let vfs = SimVfs::new(42);
    let (def, positions) = test_index_def();
    let expect = BitmapSegmentExpect {
        def: def.clone(),
        positions: positions.clone(),
    };

    let mut delta = BitmapDelta::empty(2);
    let mut changes = Vec::new();
    for seq in 1..=200u64 {
        changes.push(BitmapRowChange {
            row_seq: seq,
            old_codes: None,
            new_codes: Some(vec![
                Value::Int64((seq % 15) as i64),
                Value::Text(format!("brand_{:03}", seq % 40).into()),
            ]),
        });
    }
    delta.apply_batch(Timestamp::new(5), &changes);

    let seg_ref = flush_delta_to_segment(
        &vfs,
        FileId(10),
        def.id,
        def.table,
        positions.clone(),
        &delta,
        true,
        Timestamp::ZERO,
        Timestamp::ZERO,
    )
    .unwrap();
    assert!(seg_ref.is_base);
    assert_eq!(seg_ref.row_count, 200);

    let cache = Arc::new(CountingCache::default());
    {
        let reader = BitmapSegmentReader::open(&vfs, &seg_ref, &expect, cache.clone()).unwrap();
        // Opening reads zero data blocks!
        assert_eq!(*cache.misses.lock().unwrap(), 0);
        assert_eq!(*cache.hits.lock().unwrap(), 0);

        let bm = reader
            .get_value(0, Polarity::Add, &Value::Int64(7))
            .unwrap()
            .unwrap();
        assert_eq!(
            bm.len(),
            (1..=200u64).filter(|s| s % 15 == 7).count() as u64
        );
        assert_eq!(*cache.misses.lock().unwrap(), 1);

        // Second lookup hits cache.
        let bm2 = reader
            .get_value(0, Polarity::Add, &Value::Int64(7))
            .unwrap()
            .unwrap();
        assert_eq!(bm, bm2);
        assert_eq!(*cache.hits.lock().unwrap(), 1);
    }
    // Dropping reader evicts its cached blocks.
    assert!(*cache.evictions.lock().unwrap() >= 1);

    // Corruption checks: flip header byte, data block byte, metadata byte, footer byte.
    let name = file_name(FileId(10), FileKind::IndexSegment);
    let orig = vfs
        .open_read(&name)
        .unwrap()
        .read_at(0, seg_ref.file.len as usize)
        .unwrap();

    for (label, pos) in [
        ("header", 0usize),
        ("data_block", 12usize),
        ("footer", orig.len() - 10),
        ("footer_crc", orig.len() - 1),
    ] {
        let mut corrupt = orig.clone();
        corrupt[pos] ^= 0xFF;
        let bad_name = file_name(FileId(99), FileKind::IndexSegment);
        let mut f = vfs.create(&bad_name).unwrap();
        f.append(&corrupt).unwrap();
        f.sync().unwrap();
        let mut bad_ref = seg_ref;
        bad_ref.file.id = FileId(99);
        let res = BitmapSegmentReader::open(
            &vfs,
            &bad_ref,
            &expect,
            Arc::new(NoopSegmentCache::unlimited()),
        );
        if label == "data_block" {
            // Open succeeds (footer+meta intact), reading the corrupted data block fails!
            let r = res.unwrap();
            let err = r.get_value(0, Polarity::Add, &Value::Int64(0));
            assert!(err.is_err(), "expected block CRC error for {label}");
        } else {
            assert!(res.is_err(), "expected open error for {label}");
        }
        vfs.remove(&bad_name).unwrap();
    }
}

#[test]
fn merge_policy_thresholds() {
    let seg = |id: u64, is_base: bool, rows: u64| rizzdb_log::manifest::IndexSegmentRef {
        file: rizzdb_log::files::FileRef {
            id: FileId(id),
            len: 100,
            footer_crc: 1,
        },
        is_base,
        min_ts: Timestamp::new(id),
        max_ts: Timestamp::new(id),
        row_count: rows,
    };
    let base = seg(1, true, 10_000);
    // <= 4 deltas -> None.
    assert_eq!(
        plan_merge(
            Some(&base),
            &[
                seg(2, false, 10),
                seg(3, false, 10),
                seg(4, false, 10),
                seg(5, false, 10)
            ]
        ),
        None
    );
    // 5 deltas with 50 total rows (0.5% <= 2%) -> DeltaMerge.
    assert_eq!(
        plan_merge(
            Some(&base),
            &[
                seg(2, false, 10),
                seg(3, false, 10),
                seg(4, false, 10),
                seg(5, false, 10),
                seg(6, false, 10),
            ]
        ),
        Some(MergePlan::DeltaMerge)
    );
    // Single delta exceeding 2% (250 / 10_000 = 2.5%) -> BaseMerge immediately.
    assert_eq!(
        plan_merge(Some(&base), &[seg(2, false, 250)]),
        Some(MergePlan::BaseMerge)
    );
    // 5 deltas with 250 total rows (2.5% > 2%) -> BaseMerge.
    assert_eq!(
        plan_merge(
            Some(&base),
            &[
                seg(2, false, 50),
                seg(3, false, 50),
                seg(4, false, 50),
                seg(5, false, 50),
                seg(6, false, 50),
            ]
        ),
        Some(MergePlan::BaseMerge)
    );
    // No base + 5 deltas -> BaseMerge.
    assert_eq!(
        plan_merge(
            None,
            &[
                seg(2, false, 1),
                seg(3, false, 1),
                seg(4, false, 1),
                seg(5, false, 1),
                seg(6, false, 1),
            ]
        ),
        Some(MergePlan::BaseMerge)
    );
}

#[derive(Clone, Debug)]
enum Op {
    Insert(u64, i64, u8),
    Update(u64, i64, u8),
    Delete(u64),
    FlushDelta,
    DeltaMerge,
    BaseMerge,
}

fn op_strategy() -> impl Strategy<Value = Op> {
    prop_oneof![
        4 => (1u64..60, 0i64..12, 0u8..8).prop_map(|(r, c, b)| Op::Insert(r, c, b)),
        4 => (1u64..60, 0i64..12, 0u8..8).prop_map(|(r, c, b)| Op::Update(r, c, b)),
        2 => (1u64..60).prop_map(Op::Delete),
        2 => Just(Op::FlushDelta),
        1 => Just(Op::DeltaMerge),
        1 => Just(Op::BaseMerge),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(40))]
    #[test]
    fn segmented_bitmap_matches_oracle_across_flushes_merges_and_mvcc(ops in prop::collection::vec(op_strategy(), 1..80)) {
        let vfs = SimVfs::new(7);
        let (def, positions) = test_index_def();
        let expect = BitmapSegmentExpect {
            def: def.clone(),
            positions: positions.clone(),
        };
        let cache: Arc<dyn SegmentCache> = Arc::new(CountingCache::default());

        let mut next_file_id = 1u64;
        let mut ts = 0u64;
        // Ground-truth table state at every timestamp.
        let mut truth: BTreeMap<u64, Vec<Value>> = BTreeMap::new();
        let mut history: BTreeMap<Timestamp, BTreeMap<u64, Vec<Value>>> = BTreeMap::new();
        history.insert(Timestamp::ZERO, truth.clone());

        let mut snap = BitmapSnapshot::empty(def.id, def.table, positions.clone(), Timestamp::ZERO, Timestamp::ZERO);

        for op in ops {
            match op {
                Op::Insert(row, c, b) => {
                    if truth.contains_key(&row) {
                        continue;
                    }
                    ts += 1;
                    let codes = vec![Value::Int64(c), Value::Text(format!("b{b}").into())];
                    truth.insert(row, codes.clone());
                    snap.active.apply_batch(
                        Timestamp::new(ts),
                        &[BitmapRowChange {
                            row_seq: row,
                            old_codes: None,
                            new_codes: Some(codes),
                        }],
                    );
                    snap.upper = Timestamp::new(ts);
                    history.insert(Timestamp::new(ts), truth.clone());
                }
                Op::Update(row, c, b) => {
                    let Some(old) = truth.get(&row).cloned() else {
                        continue;
                    };
                    ts += 1;
                    let new = vec![Value::Int64(c), Value::Text(format!("b{b}").into())];
                    truth.insert(row, new.clone());
                    snap.active.apply_batch(
                        Timestamp::new(ts),
                        &[BitmapRowChange {
                            row_seq: row,
                            old_codes: Some(old),
                            new_codes: Some(new),
                        }],
                    );
                    snap.upper = Timestamp::new(ts);
                    history.insert(Timestamp::new(ts), truth.clone());
                }
                Op::Delete(row) => {
                    let Some(old) = truth.remove(&row) else {
                        continue;
                    };
                    ts += 1;
                    snap.active.apply_batch(
                        Timestamp::new(ts),
                        &[BitmapRowChange {
                            row_seq: row,
                            old_codes: Some(old),
                            new_codes: None,
                        }],
                    );
                    snap.upper = Timestamp::new(ts);
                    history.insert(Timestamp::new(ts), truth.clone());
                }
                Op::FlushDelta => {
                    if snap.active.is_empty() {
                        continue;
                    }
                    let fid = FileId(next_file_id);
                    next_file_id += 1;
                    let as_base = snap.base.is_none() && snap.deltas.is_empty() && snap.active.live_del.is_empty() && snap.active.positions.iter().all(|p| p.del.is_empty());
                    let seg_ref = flush_delta_to_segment(
                        &vfs,
                        fid,
                        def.id,
                        def.table,
                        positions.clone(),
                        &snap.active,
                        as_base,
                        snap.lower,
                        snap.lower,
                    ).unwrap();
                    let reader = Arc::new(BitmapSegmentReader::open(&vfs, &seg_ref, &expect, cache.clone()).unwrap());
                    if as_base {
                        snap.base = Some(reader);
                    } else {
                        snap.deltas.push(reader);
                    }
                    snap.active = BitmapDelta::empty(positions.len());
                }
                Op::DeltaMerge => {
                    if snap.deltas.len() < 2 {
                        continue;
                    }
                    let fid = FileId(next_file_id);
                    next_file_id += 1;
                    let (seg_ref, new_lower) = merge_bitmap_segments(
                        &vfs,
                        fid,
                        def.id,
                        def.table,
                        positions.clone(),
                        None,
                        &snap.deltas,
                        false,
                        snap.lower,
                    ).unwrap();
                    let reader = Arc::new(BitmapSegmentReader::open(&vfs, &seg_ref, &expect, cache.clone()).unwrap());
                    snap.deltas = vec![reader];
                    snap.lower = snap.lower.max(new_lower);
                }
                Op::BaseMerge => {
                    if snap.base.is_none() && snap.deltas.is_empty() {
                        continue;
                    }
                    let fid = FileId(next_file_id);
                    next_file_id += 1;
                    // Advance horizon halfway toward current ts to exercise dirty pruning.
                    let horizon = Timestamp::new(snap.lower.get().max(ts / 2));
                    let (seg_ref, new_lower) = merge_bitmap_segments(
                        &vfs,
                        fid,
                        def.id,
                        def.table,
                        positions.clone(),
                        snap.base.as_deref(),
                        &snap.deltas,
                        true,
                        horizon,
                    ).unwrap();
                    let reader = Arc::new(BitmapSegmentReader::open(&vfs, &seg_ref, &expect, cache.clone()).unwrap());
                    snap.base = Some(reader);
                    snap.deltas.clear();
                    snap.lower = snap.lower.max(new_lower);
                }
            }

            // 1. Verify exact state at `upper`.
            let live_actual: Vec<u64> = snap.live_rows_at_upper().iter().collect();
            let live_expected: Vec<u64> = truth.keys().copied().collect();
            prop_assert_eq!(live_actual, live_expected);

            for pos in 0..2 {
                let mut expected_counts: BTreeMap<Value, usize> = BTreeMap::new();
                for vals in truth.values() {
                    *expected_counts.entry(vals[pos].clone()).or_default() += 1;
                }
                let actual_counts = snap
                    .clean_value_counts(
                        pos,
                        None,
                        &Candidates::new(),
                        &rizzdb_core::ctx::Unmetered { micros: 0 },
                    )
                    .unwrap();
                prop_assert_eq!(actual_counts, expected_counts);

                // Also test filtered clean counts with DenseCandidates over even row IDs.
                let even_rows = Candidates::from_sorted((1..60u64).filter(|r| r % 2 == 0));
                let dense = DenseCandidates::new(&even_rows);
                let mut expected_even: BTreeMap<Value, usize> = BTreeMap::new();
                for (&r, vals) in &truth {
                    if r % 2 == 0 {
                        *expected_even.entry(vals[pos].clone()).or_default() += 1;
                    }
                }
                let actual_even = snap
                    .clean_value_counts(
                        pos,
                        Some(&dense),
                        &Candidates::new(),
                        &rizzdb_core::ctx::Unmetered { micros: 0 },
                    )
                    .unwrap();
                prop_assert_eq!(actual_even, expected_even);
            }

            // 2. Verify MVCC historical snapshot property for every `read_ts >= snap.lower`.
            for (&read_ts, past_truth) in history.range(snap.lower..=snap.upper) {
                for pos in 0..2 {
                    let dirty = snap.dirty_after(pos, read_ts);
                    // Every row whose value at `read_ts` differs from `truth` at `upper` MUST be in `dirty`.
                    for row in 1..60u64 {
                        let past_v = past_truth.get(&row).map(|v| &v[pos]);
                        let now_v = truth.get(&row).map(|v| &v[pos]);
                        if past_v != now_v {
                            prop_assert!(
                                dirty.contains(row),
                                "row {row} pos {pos} changed between {read_ts} and {} but missing from dirty",
                                snap.upper
                            );
                        }
                    }
                    // For a sampled value, `condition_candidates` must be a superset of past_truth matches.
                    let unmetered = rizzdb_core::ctx::Unmetered { micros: 0 };
                    let target = if pos == 0 { Value::Int64(0) } else { Value::Text("b0".into()) };
                    let cands = snap.condition_candidates(pos, std::slice::from_ref(&target), read_ts, &unmetered).unwrap();
                    for (&row, vals) in past_truth {
                        if vals[pos] == target {
                            prop_assert!(cands.contains(row));
                        }
                    }
                    if pos == 0 {
                        let lo = Value::Int64(1);
                        let hi = Value::Int64(3);
                        let range_cands = snap
                            .range_candidates(
                                0,
                                std::ops::Bound::Included(&lo),
                                std::ops::Bound::Included(&hi),
                                read_ts,
                                &unmetered,
                            )
                            .unwrap();
                        for (&row, vals) in past_truth {
                            if matches!(vals[0], Value::Int64(x) if (1..=3).contains(&x)) {
                                prop_assert!(range_cands.contains(row));
                            }
                        }
                    }
                }
            }
            // Exact range parity at `upper`.
            let unmetered = rizzdb_core::ctx::Unmetered { micros: 0 };
            let lo = Value::Int64(1);
            let hi = Value::Int64(3);
            let got_range: Vec<u64> = snap
                .range_candidates(
                    0,
                    std::ops::Bound::Included(&lo),
                    std::ops::Bound::Included(&hi),
                    snap.upper,
                    &unmetered,
                )
                .unwrap()
                .iter()
                .collect();
            let exp_range: Vec<u64> = truth
                .iter()
                .filter(|(_, v)| matches!(v[0], Value::Int64(x) if (1..=3).contains(&x)))
                .map(|(&r, _)| r)
                .collect();
            prop_assert_eq!(got_range, exp_range);
        }
    }
}

#[test]
fn level_tree_range_union_sublinear_reads_exactness_and_corruption() {
    use std::ops::Bound;

    use crate::segment::bitmap::{BitmapSegmentWriter, LEVEL_FANOUT};

    let vfs = SimVfs::new(0x56_78_20);
    let cache = Arc::new(CountingCache::default());
    let def = IndexDef {
        id: IndexId::new(77),
        table: TableId::new(9),
        name: "idx_price_bands".to_owned(),
        kind: IndexKind::Bitmap {
            columns: vec![BitmapColumn {
                column: ColumnId::new(1),
                bands: None,
            }],
        },
    };
    let positions = vec![PositionHeader {
        column: ColumnId::new(1),
        data_type: DataType::Int64,
        bands: None,
    }];
    let expect = BitmapSegmentExpect {
        def: def.clone(),
        positions: positions.clone(),
    };

    // Build a 64-key base segment where each key spans ~36 KiB (> TARGET_BLOCK_BYTES = 32 KiB)
    // so every key occupies its own leaf block, plus a leading `Value::Null` key.
    let fid = FileId(100);
    let mut writer = BitmapSegmentWriter::create(&vfs, fid, positions.clone())
        .unwrap()
        .with_level_trees(true);
    writer.begin_stream(0, Polarity::Add).unwrap();

    let mut truth: BTreeMap<Value, Candidates> = BTreeMap::new();
    let mut live = Candidates::new();

    // NULL rows (must NEVER be matched by any range query, even Bound::Unbounded lower).
    let mut null_bm = Candidates::new();
    for i in 0..20u64 {
        let seq = 1 + i;
        null_bm.insert(seq);
        live.insert(seq);
    }
    writer.push_entry(Value::Null, null_bm.clone()).unwrap();
    truth.insert(Value::Null, null_bm);

    // 64 Int64 keys (0..64), each with 5 bitmap-container chunks (~40 KiB serialized, > 32 KiB
    // TARGET_BLOCK_BYTES) so each key forces its own leaf block -> 64 leaf blocks -> 3 tree levels.
    // Using 5 dense-ish chunks (4,097 alternating values per chunk -> 8 KiB roaring bitmap container)
    // runs ~50x faster than 2,100 singleton chunks while keeping > 32 KiB per key.
    const NUM_KEYS: i64 = 64;
    for k in 0..NUM_KEYS {
        let mut seqs = Vec::with_capacity(5 * 4_097);
        for chunk in 0..5u64 {
            let base = ((chunk * 64 + k as u64 + 1) << 16) + 1;
            for i in 0..4_097u64 {
                seqs.push(base + i * 2);
            }
        }
        let bm = Candidates::from_sorted(seqs);
        live.or_assign(&bm);
        writer.push_entry(Value::Int64(k), bm.clone()).unwrap();
        truth.insert(Value::Int64(k), bm);
    }

    let seg_ref = writer
        .finish(
            def.id,
            def.table,
            true,
            Timestamp::ZERO,
            Timestamp::new(10),
            Timestamp::ZERO,
            live.len(),
            live.clone(),
            Candidates::new(),
        )
        .unwrap();

    let reader =
        Arc::new(BitmapSegmentReader::open(&vfs, &seg_ref, &expect, cache.clone()).unwrap());
    assert!(
        reader.blocks(0, Polarity::Add).len() >= 64,
        "expected >= 64 leaf blocks, got {}",
        reader.blocks(0, Polarity::Add).len()
    );
    let levels = reader.level_trees(0);
    assert!(
        levels.len() >= 2,
        "expected >= 2 level-tree levels for 64 blocks (fanout={LEVEL_FANOUT}), got {}",
        levels.len()
    );
    assert_eq!(reader.verify_all_blocks().unwrap(), seg_ref.file.len);

    // Sublinear read check on wide 50-key interior range [10..=59]: O(log N) nodes, far below 50!
    let unmetered = rizzdb_core::ctx::Unmetered { micros: 0 };
    let mut got_wide = Candidates::new();
    let stats = reader
        .range_union_with_stats(
            0,
            Polarity::Add,
            Bound::Included(&Value::Int64(10)),
            Bound::Included(&Value::Int64(59)),
            &mut got_wide,
            &unmetered,
        )
        .unwrap();
    let total_reads = stats.level_nodes_read + stats.leaf_blocks_read;
    assert!(
        stats.level_nodes_read > 0 && total_reads <= 12,
        "expected sublinear level-tree reads (<= 12) for 50-block range, got {stats:?}"
    );

    // Exhaustive bound-combination exactness vs ground truth (including NULL exclusion & empty).
    let test_ranges: Vec<(Bound<Value>, Bound<Value>)> = vec![
        (
            Bound::Included(Value::Int64(10)),
            Bound::Included(Value::Int64(59)),
        ),
        (
            Bound::Excluded(Value::Int64(10)),
            Bound::Excluded(Value::Int64(59)),
        ),
        (Bound::Unbounded, Bound::Included(Value::Int64(5))),
        (Bound::Unbounded, Bound::Excluded(Value::Int64(0))),
        (Bound::Included(Value::Int64(60)), Bound::Unbounded),
        (Bound::Unbounded, Bound::Unbounded),
        (
            Bound::Included(Value::Int64(31)),
            Bound::Included(Value::Int64(31)),
        ),
        (
            Bound::Included(Value::Int64(40)),
            Bound::Included(Value::Int64(20)),
        ),
        (
            Bound::Excluded(Value::Int64(20)),
            Bound::Included(Value::Int64(20)),
        ),
        (
            Bound::Included(Value::Int64(100)),
            Bound::Included(Value::Int64(200)),
        ),
    ];
    for (lo, hi) in &test_ranges {
        let mut actual = Candidates::new();
        reader
            .range_union(
                0,
                Polarity::Add,
                lo.as_ref(),
                hi.as_ref(),
                &mut actual,
                &unmetered,
            )
            .unwrap();
        let mut expected = Candidates::new();
        for (v, bm) in &truth {
            if *v == Value::Null {
                continue;
            }
            let lo_ok = match lo {
                Bound::Unbounded => true,
                Bound::Included(x) => v >= x,
                Bound::Excluded(x) => v > x,
            };
            let hi_ok = match hi {
                Bound::Unbounded => true,
                Bound::Included(x) => v <= x,
                Bound::Excluded(x) => v < x,
            };
            if lo_ok && hi_ok {
                expected.or_assign(bm);
            }
        }
        assert_eq!(
            actual, expected,
            "range_union mismatch for ({lo:?}, {hi:?})"
        );
        let card_ub =
            reader.range_cardinality_upper_bound(0, Polarity::Add, lo.as_ref(), hi.as_ref());
        assert!(
            card_ub >= expected.len(),
            "range_cardinality_upper_bound {card_ub} < exact {} for ({lo:?}, {hi:?})",
            expected.len()
        );
        if expected.is_empty() && matches!(lo, Bound::Included(Value::Int64(100))) {
            assert_eq!(card_ub, 0);
        }
    }

    // Signed delta + active overlay moving rows into, out of, and within [10..=59].
    let mut delta = BitmapDelta::empty(1);
    let r_out = ((15u64 + 1) << 16) + 1; // currently in key 15 (inside range) -> move to 2 (outside)
    let r_in = ((3u64 + 1) << 16) + 1; // currently in key 3 (outside) -> move to 25 (inside)
    let r_stay = ((20u64 + 1) << 16) + 1; // currently in key 20 (inside) -> move to 45 (still inside)
    delta.apply_batch(
        Timestamp::new(11),
        &[
            BitmapRowChange {
                row_seq: r_out,
                old_codes: Some(vec![Value::Int64(15)]),
                new_codes: Some(vec![Value::Int64(2)]),
            },
            BitmapRowChange {
                row_seq: r_in,
                old_codes: Some(vec![Value::Int64(3)]),
                new_codes: Some(vec![Value::Int64(25)]),
            },
            BitmapRowChange {
                row_seq: r_stay,
                old_codes: Some(vec![Value::Int64(20)]),
                new_codes: Some(vec![Value::Int64(45)]),
            },
        ],
    );
    let snap = BitmapSnapshot {
        index: def.id,
        table: def.table,
        positions: positions.clone(),
        base: Some(Arc::clone(&reader)),
        deltas: Vec::new(),
        frozen: Vec::new(),
        active: delta,
        lower: Timestamp::ZERO,
        upper: Timestamp::new(11),
    };
    let at_upper = snap
        .range_candidates(
            0,
            Bound::Included(&Value::Int64(10)),
            Bound::Included(&Value::Int64(59)),
            Timestamp::new(11),
            &unmetered,
        )
        .unwrap();
    assert!(
        !at_upper.contains(r_out),
        "row moved out of range must be excluded"
    );
    assert!(
        at_upper.contains(r_in),
        "row moved into range must be included"
    );
    assert!(
        at_upper.contains(r_stay),
        "row moved within range must remain included"
    );
    assert!(!at_upper.contains(1), "NULL row must remain excluded");
    // Historical snapshot before ts=11 must still conservatively contain r_out (via dirty_after).
    let at_old = snap
        .range_candidates(
            0,
            Bound::Included(&Value::Int64(10)),
            Bound::Included(&Value::Int64(59)),
            Timestamp::new(10),
            &unmetered,
        )
        .unwrap();
    assert!(
        at_old.contains(r_out),
        "historical snapshot must conservatively retain dirty r_out"
    );

    // Cache eviction & CRC-32C corruption detection on a level-tree node block.
    let first_node = levels[0][0].clone();
    reader.evict_from_cache();
    let name = file_name(fid, FileKind::IndexSegment);
    let mut raw = vfs
        .open_read(&name)
        .unwrap()
        .read_at(0, seg_ref.file.len as usize)
        .unwrap();
    raw[first_node.offset as usize] ^= 0xFF;
    let bad_fid = FileId(101);
    let bad_name = file_name(bad_fid, FileKind::IndexSegment);
    let mut bad_f = vfs.create(&bad_name).unwrap();
    bad_f.append(&raw).unwrap();
    bad_f.sync().unwrap();
    let mut bad_ref = seg_ref;
    bad_ref.file.id = bad_fid;
    let bad_reader = BitmapSegmentReader::open(
        &vfs,
        &bad_ref,
        &expect,
        Arc::new(NoopSegmentCache::unlimited()),
    )
    .unwrap();
    let err = bad_reader.read_level_node(&first_node).unwrap_err();
    assert!(
        matches!(err, rizzdb_core::Error::CheckpointCorrupted(_)),
        "expected CheckpointCorrupted on flipped level-node byte, got {err:?}"
    );
    let err_verify = bad_reader.verify_all_blocks().unwrap_err();
    assert!(matches!(
        err_verify,
        rizzdb_core::Error::CheckpointCorrupted(_)
    ));
}

#[test]
fn bitmap_snapshot_clean_value_counts_enforces_budget_and_cancel() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    struct TestRes {
        budget: usize,
        used: AtomicUsize,
        cancelled: AtomicBool,
    }
    impl rizzdb_core::ctx::Resources for TestRes {
        fn check_cancel(&self) -> rizzdb_core::Result<()> {
            if self.cancelled.load(Ordering::Relaxed) {
                Err(rizzdb_core::Error::cancelled(
                    rizzdb_core::CancelKind::UserRequest,
                ))
            } else {
                Ok(())
            }
        }
        fn reserve(&self, bytes: usize) -> rizzdb_core::Result<()> {
            let prev = self.used.fetch_add(bytes, Ordering::Relaxed);
            if prev.saturating_add(bytes) > self.budget {
                self.used.fetch_sub(bytes, Ordering::Relaxed);
                return Err(rizzdb_core::Error::MemoryBudgetExceeded {
                    used: prev + bytes,
                    budget: self.budget,
                });
            }
            Ok(())
        }
        fn release(&self, bytes: usize) {
            self.used.fetch_sub(bytes, Ordering::Relaxed);
        }
        fn metered(&self) -> bool {
            true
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

    let mut delta = BitmapDelta::empty(1);
    let changes: Vec<BitmapRowChange> = (0..100u64)
        .map(|i| BitmapRowChange {
            row_seq: i + 1,
            old_codes: None,
            new_codes: Some(vec![Value::text(&format!("distinct_value_{i:04}_padding"))]),
        })
        .collect();
    delta.apply_batch(Timestamp::new(1), &changes);
    let snap = BitmapSnapshot {
        index: IndexId::new(1),
        table: TableId::new(1),
        positions: vec![PositionHeader {
            column: ColumnId::new(1),
            data_type: DataType::Text,
            bands: None,
        }],
        base: None,
        deltas: Vec::new(),
        frozen: Vec::new(),
        active: delta,
        lower: Timestamp::ZERO,
        upper: Timestamp::new(1),
    };

    let tight = TestRes {
        budget: 512,
        used: AtomicUsize::new(0),
        cancelled: AtomicBool::new(false),
    };
    assert!(matches!(
        snap.clean_value_counts(0, None, &Candidates::new(), &tight),
        Err(rizzdb_core::Error::MemoryBudgetExceeded { .. })
    ));
    assert_eq!(tight.used.load(Ordering::Relaxed), 0);

    let cancelled = TestRes {
        budget: 1 << 20,
        used: AtomicUsize::new(0),
        cancelled: AtomicBool::new(true),
    };
    assert!(matches!(
        snap.clean_value_counts(0, None, &Candidates::new(), &cancelled),
        Err(rizzdb_core::Error::QueryCancelled { .. })
    ));
}

#[test]
fn seg_writer_poisons_after_write_error() {
    use crate::segment::container::SegWriter;
    use rizzdb_log::manifest::IndexSegmentFamily;

    let vfs = SimVfs::new(0x5E6_BAD1);
    let mut writer = SegWriter::create(&vfs, FileId(99), true).unwrap();
    // Large write (> 64 KiB buffer) flushes directly to VfsFile::append.
    let big = vec![0xABu8; 70 * 1024];
    vfs.fail_writes(1.0);
    let err = writer.write_bytes(&big).unwrap_err();
    assert!(matches!(err, rizzdb_core::Error::Io(_)));
    vfs.clear_faults();

    // Writer must remain poisoned for subsequent writes and finish.
    let err = writer.write_bytes(b"trailing").unwrap_err();
    assert!(
        matches!(err, rizzdb_core::Error::Io(ref io) if io.message.contains("poisoned")),
        "expected poisoned write_bytes error, got {err:?}"
    );
    let err = writer
        .finish(
            IndexSegmentFamily::Bitmap,
            b"meta",
            true,
            Timestamp::ZERO,
            Timestamp::new(1),
            0,
            0,
        )
        .unwrap_err();
    assert!(
        matches!(err, rizzdb_core::Error::Io(ref io) if io.message.contains("poisoned")),
        "expected poisoned finish error, got {err:?}"
    );
}

#[test]
fn seg_envelope_rejects_footer_flags_and_meta_header_mismatches() {
    use crate::segment::bitmap::BitmapSegmentWriter;
    use crate::segment::container::{FOOTER_LEN, get_seg_meta_ts_range, put_seg_meta_ts_range};
    use crate::segment::verify_segment_envelope;
    use rizzdb_log::manifest::IndexSegmentFamily;

    // 1. `lower_ts > max_ts` rejected by `get_seg_meta_ts_range`.
    let mut w = rizzdb_log::codec::Writer::new();
    put_seg_meta_ts_range(
        &mut w,
        Timestamp::new(1),
        Timestamp::new(5),
        Timestamp::new(6),
        1,
    );
    let bytes = w.into_bytes();
    let mut r = rizzdb_log::codec::Reader::new(&bytes);
    let err = get_seg_meta_ts_range(&mut r, "test.seg").unwrap_err();
    assert!(
        matches!(err, rizzdb_core::Error::CheckpointCorrupted(ref c) if c.reason.contains("lower_ts > max_ts")),
        "expected lower_ts > max_ts error, got {err:?}"
    );

    // 2. Write a valid Bitmap segment and verify `footer.flags` family mismatch is rejected at
    //    both `verify_segment_envelope` and reader open, and wrong `(IndexId, TableId)` is rejected.
    let vfs = SimVfs::new(0x5E6_F1A6);
    let (def, positions) = test_index_def();
    let expect = BitmapSegmentExpect {
        def: def.clone(),
        positions: positions.clone(),
    };
    let mut bw = BitmapSegmentWriter::create(&vfs, FileId(1), positions).unwrap();
    bw.begin_stream(0, Polarity::Add).unwrap();
    bw.push_entry(Value::Int64(42), Candidates::from_sorted(vec![1]))
        .unwrap();
    let live = Candidates::from_sorted(vec![1]);
    let seg_ref = bw
        .finish(
            def.id,
            def.table,
            true,
            Timestamp::ZERO,
            Timestamp::new(10),
            Timestamp::new(5),
            1,
            live,
            Candidates::new(),
        )
        .unwrap();

    let cache: Arc<dyn SegmentCache> = Arc::new(NoopSegmentCache::new(
        rizzdb_core::MemoryManager::unlimited(),
    ));
    // Valid family passes.
    verify_segment_envelope(&vfs, &seg_ref, IndexSegmentFamily::Bitmap, cache.as_ref()).unwrap();
    // Wrong family tag rejected by envelope validator.
    assert!(
        verify_segment_envelope(
            &vfs,
            &seg_ref,
            IndexSegmentFamily::JsonBitmap,
            cache.as_ref(),
        )
        .is_err()
    );
    assert!(
        verify_segment_envelope(&vfs, &seg_ref, IndexSegmentFamily::Fulltext, cache.as_ref())
            .is_err()
    );

    // Wrong expected IndexId/TableId rejected via shared `get_seg_meta_header`.
    let mut wrong_def = def;
    wrong_def.id = IndexId::new(99);
    let wrong_expect = BitmapSegmentExpect {
        def: wrong_def,
        positions: expect.positions,
    };
    assert!(BitmapSegmentReader::open(&vfs, &seg_ref, &wrong_expect, cache.clone()).is_err());

    // Tampered reserved footer flag byte (with recomputed footer CRC) rejected by envelope validator.
    let name = file_name(FileId(1), FileKind::IndexSegment);
    let mut raw = vfs.open_read(&name).unwrap().read_all().unwrap();
    let footer_start = raw.len() - FOOTER_LEN;
    raw[footer_start + 38] = 1; // reserved flag byte 2
    let new_crc = rizzdb_log::crc32c(&raw[footer_start..footer_start + 44]);
    raw[footer_start + 44..footer_start + 48].copy_from_slice(&new_crc.to_le_bytes());
    vfs.remove(&name).unwrap();
    vfs.create(&name).unwrap().append(&raw).unwrap();
    let mut tampered_ref = seg_ref;
    tampered_ref.file.footer_crc = new_crc;
    assert!(
        verify_segment_envelope(
            &vfs,
            &tampered_ref,
            IndexSegmentFamily::Bitmap,
            cache.as_ref(),
        )
        .is_err()
    );
}

// ---------------------------------------------------------------------------
// Parameterized conformance suites for SegmentDelta, SegmentReader, SegmentCache
// ---------------------------------------------------------------------------

struct DeltaFixture<D: super::SegmentDelta> {
    name: &'static str,
    empty: fn() -> D,
    insert_row: fn(u64) -> D::RowChange,
    update_row: fn(u64) -> D::RowChange,
    delete_row: fn(u64) -> D::RowChange,
    noop_row: fn(u64) -> D::RowChange,
    recomputed_bytes: fn(&D) -> u64,
    assert_row1_alive: fn(&D),
    assert_equivalent: fn(&D, &D),
}

fn verify_segment_delta_contract<D: super::SegmentDelta>(fx: &DeltaFixture<D>) {
    // 1. Fresh empty delta invariants.
    let mut d = (fx.empty)();
    assert!(d.is_empty(), "{}: fresh delta must be empty", fx.name);
    assert_eq!(d.min_ts(), None, "{}: fresh min_ts must be None", fx.name);
    assert_eq!(
        d.max_ts(),
        Timestamp::ZERO,
        "{}: fresh max_ts must be 0",
        fx.name
    );
    assert!(
        d.can_flush_as_base(),
        "{}: fresh delta must allow base flush",
        fx.name
    );
    assert_eq!(
        d.approx_bytes(),
        0,
        "{}: fresh approx_bytes must be 0",
        fx.name
    );
    assert!(
        !d.prune_horizon(Timestamp::new(10)),
        "{}: pruning empty delta must return false",
        fx.name
    );

    // 2. Pure (None, None) no-op on empty delta must leave it untouched.
    d.apply_row_changes(Timestamp::new(5), &[(fx.noop_row)(1)]);
    assert!(
        d.is_empty(),
        "{}: (None, None) on empty delta must remain empty",
        fx.name
    );
    assert_eq!(d.min_ts(), None);
    assert_eq!(d.max_ts(), Timestamp::ZERO);

    // 3. Insert rows 1, 2, 3 then apply (None, None) targeting EXISTING local row 1
    //    (both single-element and strictly-sorted multi-element batch): must NEVER corrupt
    //    or delete row 1!
    let inserts = vec![(fx.insert_row)(1), (fx.insert_row)(2), (fx.insert_row)(3)];
    d.apply_row_changes(Timestamp::new(10), &inserts);
    assert!(!d.is_empty());
    assert_eq!(d.min_ts(), Some(Timestamp::new(10)));
    assert_eq!(d.max_ts(), Timestamp::new(10));
    assert!(d.can_flush_as_base());
    let bytes_before_noop = d.approx_bytes();
    assert!(bytes_before_noop > 0);
    (fx.assert_row1_alive)(&d);

    // Single-change no-op on existing local row 1.
    d.apply_row_changes(Timestamp::new(11), &[(fx.noop_row)(1)]);
    (fx.assert_row1_alive)(&d);
    assert_eq!(d.approx_bytes(), bytes_before_noop);
    assert_eq!(d.max_ts(), Timestamp::new(10));

    // Strictly-sorted multi-change batch containing no-op on existing local row 1 and row 2.
    d.apply_row_changes(Timestamp::new(12), &[(fx.noop_row)(1), (fx.noop_row)(2)]);
    (fx.assert_row1_alive)(&d);
    assert_eq!(d.approx_bytes(), bytes_before_noop);
    assert_eq!(d.max_ts(), Timestamp::new(10));

    // 4. Single-by-single vs batch parity (sorted unique + mixed updates/deletes, including both
    //    local-insert cancellation on row 30 and pre-existing tombstone on row 99).
    let ops_t1 = vec![
        (fx.insert_row)(10),
        (fx.insert_row)(20),
        (fx.insert_row)(30),
    ];
    let ops_t2 = vec![
        (fx.update_row)(10),
        (fx.noop_row)(20),
        (fx.delete_row)(30),
        (fx.delete_row)(99),
    ];
    let mut one_by_one = (fx.empty)();
    for ch in &ops_t1 {
        one_by_one.apply_row_changes(Timestamp::new(20), std::slice::from_ref(ch));
    }
    for ch in &ops_t2 {
        one_by_one.apply_row_changes(Timestamp::new(25), std::slice::from_ref(ch));
    }
    let mut batched = (fx.empty)();
    batched.apply_row_changes(Timestamp::new(20), &ops_t1);
    batched.apply_row_changes(Timestamp::new(25), &ops_t2);

    assert_eq!(one_by_one.is_empty(), batched.is_empty());
    assert_eq!(one_by_one.min_ts(), batched.min_ts());
    assert_eq!(one_by_one.max_ts(), batched.max_ts());
    assert_eq!(one_by_one.can_flush_as_base(), batched.can_flush_as_base());
    (fx.assert_equivalent)(&one_by_one, &batched);
    assert!(
        !batched.can_flush_as_base(),
        "{}: delta with delete must not allow base flush",
        fx.name
    );
    assert_eq!(batched.min_ts(), Some(Timestamp::new(20)));
    assert_eq!(batched.max_ts(), Timestamp::new(25));

    // 5. `approx_bytes` vs recompute stays in tight agreement (no drift or zeroing).
    let inc = batched.approx_bytes();
    let rec = (fx.recomputed_bytes)(&batched);
    assert!(
        inc > 0 && rec > 0,
        "{}: non-empty delta bytes must be > 0",
        fx.name
    );
    let hi = inc.max(rec);
    let lo = inc.min(rec);
    assert!(
        hi <= lo.saturating_mul(2).saturating_add(256),
        "{}: approx_bytes ({inc}) diverged from recompute ({rec})",
        fx.name
    );

    // 6. `prune_horizon` removes settled dirty entries and is idempotent.
    assert!(batched.prune_horizon(Timestamp::new(20)));
    assert!(!batched.prune_horizon(Timestamp::new(20)));
    assert!(batched.prune_horizon(Timestamp::new(25)));
    assert!(!batched.prune_horizon(Timestamp::new(25)));
}

#[test]
fn segment_delta_conformance_all_families() {
    use super::fulltext::{FtsDelta, FtsRowChange};
    use super::json_bitmap::{JsonBitmapDelta, JsonKey, JsonRowChange, PreparedJsonKeySet};
    use crate::fts::{FtsInsertScratch, PreparedFtsDoc};

    // BitmapDelta
    verify_segment_delta_contract(&DeltaFixture::<BitmapDelta> {
        name: "BitmapDelta",
        empty: || BitmapDelta::empty(1),
        insert_row: |r| BitmapRowChange {
            row_seq: r,
            old_codes: None,
            new_codes: Some(vec![Value::Int64(r as i64)]),
        },
        update_row: |r| BitmapRowChange {
            row_seq: r,
            old_codes: Some(vec![Value::Int64(r as i64)]),
            new_codes: Some(vec![Value::Int64((r + 100) as i64)]),
        },
        delete_row: |r| BitmapRowChange {
            row_seq: r,
            old_codes: Some(vec![Value::Int64(r as i64)]),
            new_codes: None,
        },
        noop_row: |r| BitmapRowChange {
            row_seq: r,
            old_codes: None,
            new_codes: None,
        },
        recomputed_bytes: |d| d.recompute_approx_bytes(),
        assert_row1_alive: |d| {
            assert!(d.live_ins.contains(1), "BitmapDelta row 1 must stay live");
        },
        assert_equivalent: |a, b| {
            assert_eq!(
                Candidates::from_pbitmap(&a.live_ins),
                Candidates::from_pbitmap(&b.live_ins)
            );
            assert_eq!(
                Candidates::from_pbitmap(&a.live_del),
                Candidates::from_pbitmap(&b.live_del)
            );
            assert_eq!(a.positions.len(), b.positions.len());
            for (pa, pb) in a.positions.iter().zip(b.positions.iter()) {
                let add_a: Vec<_> = pa
                    .add
                    .iter()
                    .map(|(k, v)| (k.clone(), Candidates::from_pbitmap(v)))
                    .collect();
                let add_b: Vec<_> = pb
                    .add
                    .iter()
                    .map(|(k, v)| (k.clone(), Candidates::from_pbitmap(v)))
                    .collect();
                assert_eq!(add_a, add_b);
                let del_a: Vec<_> = pa
                    .del
                    .iter()
                    .map(|(k, v)| (k.clone(), Candidates::from_pbitmap(v)))
                    .collect();
                let del_b: Vec<_> = pb
                    .del
                    .iter()
                    .map(|(k, v)| (k.clone(), Candidates::from_pbitmap(v)))
                    .collect();
                assert_eq!(del_a, del_b);
            }
        },
    });

    // JsonBitmapDelta
    fn json_set(tag: &str) -> PreparedJsonKeySet {
        let mut s = PreparedJsonKeySet::default();
        s.keys.push(JsonKey::scalar("k", Value::text(tag)));
        s
    }
    verify_segment_delta_contract(&DeltaFixture::<JsonBitmapDelta> {
        name: "JsonBitmapDelta",
        empty: JsonBitmapDelta::empty,
        insert_row: |r| JsonRowChange {
            row_id: r,
            old: None,
            new: Some(json_set(&format!("v{r}"))),
        },
        update_row: |r| JsonRowChange {
            row_id: r,
            old: Some(json_set(&format!("v{r}"))),
            new: Some(json_set(&format!("u{r}"))),
        },
        delete_row: |r| JsonRowChange {
            row_id: r,
            old: Some(json_set(&format!("v{r}"))),
            new: None,
        },
        noop_row: |r| JsonRowChange {
            row_id: r,
            old: None,
            new: None,
        },
        recomputed_bytes: |d| {
            let mut copy = d.clone();
            copy.recompute_approx_bytes();
            copy.approx_bytes()
        },
        assert_row1_alive: |d| {
            assert!(
                d.live_ins.contains(1),
                "JsonBitmapDelta row 1 must stay live"
            );
        },
        assert_equivalent: |a, b| {
            assert_eq!(
                Candidates::from_pbitmap(&a.live_ins),
                Candidates::from_pbitmap(&b.live_ins)
            );
            assert_eq!(
                Candidates::from_pbitmap(&a.live_del),
                Candidates::from_pbitmap(&b.live_del)
            );
            let add_a: Vec<_> = a
                .add
                .iter()
                .map(|(k, v)| (k.clone(), Candidates::from_pbitmap(v)))
                .collect();
            let add_b: Vec<_> = b
                .add
                .iter()
                .map(|(k, v)| (k.clone(), Candidates::from_pbitmap(v)))
                .collect();
            assert_eq!(add_a, add_b);
            let del_a: Vec<_> = a
                .del
                .iter()
                .map(|(k, v)| (k.clone(), Candidates::from_pbitmap(v)))
                .collect();
            let del_b: Vec<_> = b
                .del
                .iter()
                .map(|(k, v)| (k.clone(), Candidates::from_pbitmap(v)))
                .collect();
            assert_eq!(del_a, del_b);
        },
    });

    // FtsDelta
    fn fts_doc(text: &str) -> PreparedFtsDoc {
        let mut s = FtsInsertScratch::default();
        PreparedFtsDoc::from_text("title", text, &mut s)
    }
    verify_segment_delta_contract(&DeltaFixture::<FtsDelta> {
        name: "FtsDelta",
        empty: FtsDelta::empty,
        insert_row: |r| FtsRowChange {
            row_id: r,
            old_doc_len: None,
            new_doc: Some(fts_doc(&format!("alpha beta doc{r}"))),
        },
        update_row: |r| {
            let old_dl = fts_doc(&format!("alpha beta doc{r}")).doc_len;
            FtsRowChange {
                row_id: r,
                old_doc_len: Some(old_dl),
                new_doc: Some(fts_doc(&format!("gamma delta doc{r}"))),
            }
        },
        delete_row: |r| {
            let old_dl = fts_doc(&format!("alpha beta doc{r}")).doc_len;
            FtsRowChange {
                row_id: r,
                old_doc_len: Some(old_dl),
                new_doc: None,
            }
        },
        noop_row: |r| FtsRowChange {
            row_id: r,
            old_doc_len: None,
            new_doc: None,
        },
        recomputed_bytes: |d| {
            let mut copy = d.clone();
            copy.recompute_approx_bytes();
            copy.approx_bytes()
        },
        assert_row1_alive: |d| {
            assert!(
                d.doc_lengths.contains_key(&1),
                "FtsDelta row 1 must remain in local doc_lengths after (None, None) no-op"
            );
            assert_eq!(
                d.doc_count_delta, 3,
                "FtsDelta doc_count_delta must not drift"
            );
        },
        assert_equivalent: |a, b| {
            assert_eq!(a.doc_count_delta, b.doc_count_delta);
            assert_eq!(a.total_doc_len_delta, b.total_doc_len_delta);
            assert_eq!(
                Candidates::from_pbitmap(&a.deleted),
                Candidates::from_pbitmap(&b.deleted)
            );
            let dl_a: Vec<_> = a.doc_lengths.iter().map(|(&k, &v)| (k, v)).collect();
            let dl_b: Vec<_> = b.doc_lengths.iter().map(|(&k, &v)| (k, v)).collect();
            assert_eq!(dl_a, dl_b);
            let terms_a: Vec<_> = a
                .terms
                .iter()
                .map(|(k, td)| (k.clone(), td.to_all_posting().bm))
                .collect();
            let terms_b: Vec<_> = b
                .terms
                .iter()
                .map(|(k, td)| (k.clone(), td.to_all_posting().bm))
                .collect();
            assert_eq!(terms_a, terms_b);
        },
    });
}

#[allow(clippy::unwrap_used)]
fn verify_segment_reader_contract<R: super::SegmentReader>(
    name: &str,
    vfs: &SimVfs,
    seg_ref: rizzdb_log::manifest::IndexSegmentRef,
    family: rizzdb_log::manifest::IndexSegmentFamily,
    open_ok: impl Fn(&SimVfs, &rizzdb_log::manifest::IndexSegmentRef) -> rizzdb_core::Result<R>,
    open_wrong_index: impl Fn(&SimVfs, &rizzdb_log::manifest::IndexSegmentRef) -> rizzdb_core::Result<R>,
) {
    let reader = Arc::new(open_ok(vfs, &seg_ref).unwrap_or_else(|e| {
        panic!("{name}: valid open failed: {e}");
    }));
    let info = reader.reader_info();
    assert_eq!(info.seg_ref, seg_ref, "{name}: seg_ref mismatch");
    assert_eq!(
        reader.file_id(),
        seg_ref.file.id,
        "{name}: file_id mismatch"
    );
    assert!(
        info.lower_ts <= seg_ref.max_ts,
        "{name}: lower_ts ({}) > max_ts ({})",
        info.lower_ts.get(),
        seg_ref.max_ts.get()
    );
    assert!(
        info.min_ts <= seg_ref.max_ts,
        "{name}: min_ts ({}) > max_ts ({})",
        info.min_ts.get(),
        seg_ref.max_ts.get()
    );
    assert!(
        reader.metadata_bytes() > 0,
        "{name}: metadata_bytes must be > 0"
    );

    // Deferred file retirement fires on final drop only.
    let queue = rizzdb_log::checkpoint::RetireQueue::default();
    reader.defer_retire(queue.clone());
    let clone = Arc::clone(&reader);
    drop(reader);
    assert!(
        queue.queued().is_empty(),
        "{name}: must not retire while Arc clone is live"
    );
    drop(clone);
    let retired = queue.queued();
    assert_eq!(
        retired,
        vec![(seg_ref.file.id, FileKind::IndexSegment)],
        "{name}: defer_retire must enqueue segment file on final drop"
    );

    // Mismatched expected IndexId rejected.
    assert!(
        open_wrong_index(vfs, &seg_ref).is_err(),
        "{name}: wrong expected IndexId must fail open"
    );

    // Mismatched FileRef length / footer_crc rejected.
    let mut bad_len = seg_ref;
    bad_len.file.len = bad_len.file.len.saturating_sub(1);
    assert!(
        open_ok(vfs, &bad_len).is_err(),
        "{name}: mismatched FileRef.len must fail open"
    );
    let mut bad_crc = seg_ref;
    bad_crc.file.footer_crc ^= 0xDEAD_BEEF;
    assert!(
        open_ok(vfs, &bad_crc).is_err(),
        "{name}: mismatched FileRef.footer_crc must fail open"
    );

    // Corrupted on-disk magic header rejected.
    let fname = file_name(seg_ref.file.id, FileKind::IndexSegment);
    let orig = vfs.open_read(&fname).unwrap().read_all().unwrap();
    let mut bad_hdr = orig.clone();
    bad_hdr[0] ^= 0xFF;
    vfs.remove(&fname).unwrap();
    vfs.create(&fname).unwrap().append(&bad_hdr).unwrap();
    assert!(
        open_ok(vfs, &seg_ref).is_err(),
        "{name}: corrupted header magic must fail open"
    );

    // Corrupted footer byte rejected by both reader open and envelope verifier.
    let mut bad_ftr = orig.clone();
    let flen = bad_ftr.len();
    bad_ftr[flen - 5] ^= 0x80;
    vfs.remove(&fname).unwrap();
    vfs.create(&fname).unwrap().append(&bad_ftr).unwrap();
    assert!(
        open_ok(vfs, &seg_ref).is_err(),
        "{name}: corrupted footer must fail open"
    );
    let cache = NoopSegmentCache::unlimited();
    assert!(
        super::verify_segment_envelope(vfs, &seg_ref, family, &cache).is_err(),
        "{name}: corrupted footer must fail envelope verification"
    );

    // Restore original clean bytes.
    vfs.remove(&fname).unwrap();
    vfs.create(&fname).unwrap().append(&orig).unwrap();
}

#[test]
fn segment_reader_conformance_all_families() {
    use super::SegmentDelta as _;
    use super::fulltext::{
        FtsDelta, FtsRowChange, FtsSegmentExpect, FtsSegmentReader, flush_fts_delta_to_segment,
    };
    use super::json_bitmap::{
        JsonBitmapDelta, JsonBitmapSegmentReader, JsonKey, JsonRowChange, JsonSegmentExpect,
        PreparedJsonKeySet, flush_json_delta_to_segment,
    };
    use crate::fts::{FtsInsertScratch, PreparedFtsDoc};
    use rizzdb_log::manifest::IndexSegmentFamily;

    let vfs = SimVfs::new(0x5E6_C0DE);
    let cache: Arc<dyn SegmentCache> = Arc::new(NoopSegmentCache::unlimited());

    // Test BOTH base (`as_base = true`) and delta (`as_base = false`, with tombstones & non-zero
    // `min_ts`) segments across every family.
    for (idx_base, as_base) in [(0u64, true), (10u64, false)] {
        // 1. BitmapSegmentReader
        let (bm_def, bm_pos) = test_index_def();
        let mut bm_delta = BitmapDelta::empty(bm_pos.len());
        bm_delta.apply_row_changes(
            Timestamp::new(10),
            &[BitmapRowChange {
                row_seq: 1,
                old_codes: None,
                new_codes: Some(vec![Value::Int64(10), Value::text("a")]),
            }],
        );
        if !as_base {
            bm_delta.apply_row_changes(
                Timestamp::new(15),
                &[BitmapRowChange {
                    row_seq: 99,
                    old_codes: Some(vec![Value::Int64(99), Value::text("old")]),
                    new_codes: None,
                }],
            );
        }
        let bm_ref = flush_delta_to_segment(
            &vfs,
            FileId(101 + idx_base),
            bm_def.id,
            bm_def.table,
            bm_pos.clone(),
            &bm_delta,
            as_base,
            Timestamp::new(5),
            Timestamp::new(50),
        )
        .unwrap();
        let bm_expect = BitmapSegmentExpect {
            def: bm_def.clone(),
            positions: bm_pos.clone(),
        };
        let mut bm_wrong_def = bm_def;
        bm_wrong_def.id = IndexId::new(999);
        let bm_wrong_expect = BitmapSegmentExpect {
            def: bm_wrong_def,
            positions: bm_pos,
        };
        verify_segment_reader_contract(
            "BitmapSegmentReader",
            &vfs,
            bm_ref,
            IndexSegmentFamily::Bitmap,
            |v, r| BitmapSegmentReader::open(v, r, &bm_expect, Arc::clone(&cache)),
            |v, r| BitmapSegmentReader::open(v, r, &bm_wrong_expect, Arc::clone(&cache)),
        );

        // 2. JsonBitmapSegmentReader
        let mut jbm_delta = JsonBitmapDelta::empty();
        let mut ks = PreparedJsonKeySet::default();
        ks.keys.push(JsonKey::scalar("env", Value::text("prod")));
        jbm_delta.apply_row_change(
            Timestamp::new(12),
            &JsonRowChange {
                row_id: 1,
                old: None,
                new: Some(ks.clone()),
            },
        );
        if !as_base {
            jbm_delta.apply_row_change(
                Timestamp::new(16),
                &JsonRowChange {
                    row_id: 99,
                    old: Some(ks),
                    new: None,
                },
            );
        }
        let jbm_ref = flush_json_delta_to_segment(
            &vfs,
            FileId(102 + idx_base),
            IndexId::new(2),
            TableId::new(1),
            ColumnId::new(3),
            &jbm_delta,
            as_base,
            Timestamp::new(5),
            Timestamp::new(50),
        )
        .unwrap();
        let jbm_expect = JsonSegmentExpect {
            index: IndexId::new(2),
            table: TableId::new(1),
            column: ColumnId::new(3),
            is_base: as_base,
        };
        let jbm_wrong = JsonSegmentExpect {
            index: IndexId::new(999),
            ..jbm_expect
        };
        verify_segment_reader_contract(
            "JsonBitmapSegmentReader",
            &vfs,
            jbm_ref,
            IndexSegmentFamily::JsonBitmap,
            |v, r| JsonBitmapSegmentReader::open(v, r, &jbm_expect, Arc::clone(&cache)),
            |v, r| JsonBitmapSegmentReader::open(v, r, &jbm_wrong, Arc::clone(&cache)),
        );

        // 3. FtsSegmentReader
        let mut fts_delta = FtsDelta::empty();
        let mut scratch = FtsInsertScratch::default();
        fts_delta.apply_row_change(
            Timestamp::new(14),
            &FtsRowChange {
                row_id: 1,
                old_doc_len: None,
                new_doc: Some(PreparedFtsDoc::from_text(
                    "hello",
                    "world rust",
                    &mut scratch,
                )),
            },
        );
        if !as_base {
            fts_delta.apply_row_change(
                Timestamp::new(18),
                &FtsRowChange {
                    row_id: 99,
                    old_doc_len: Some(3),
                    new_doc: None,
                },
            );
        }
        let fts_cols = vec![ColumnId::new(1), ColumnId::new(2)];
        let fts_ref = flush_fts_delta_to_segment(
            &vfs,
            FileId(103 + idx_base),
            IndexId::new(3),
            TableId::new(1),
            &fts_cols,
            &fts_delta,
            as_base,
            Timestamp::new(5),
            Timestamp::new(50),
        )
        .unwrap();
        let fts_expect = FtsSegmentExpect {
            index: IndexId::new(3),
            table: TableId::new(1),
            columns: fts_cols.clone(),
            is_base: as_base,
        };
        let fts_wrong = FtsSegmentExpect {
            index: IndexId::new(999),
            table: TableId::new(1),
            columns: fts_cols,
            is_base: as_base,
        };
        verify_segment_reader_contract(
            "FtsSegmentReader",
            &vfs,
            fts_ref,
            IndexSegmentFamily::Fulltext,
            |v, r| FtsSegmentReader::open(v, r, &fts_expect, Arc::clone(&cache)),
            |v, r| FtsSegmentReader::open(v, r, &fts_wrong, Arc::clone(&cache)),
        );
    }
}

#[test]
fn segment_cache_contract_noop_and_counting() {
    // 1. NoopSegmentCache never caches, accepts all eviction calls safely, and exposes memory.
    let noop = NoopSegmentCache::unlimited();
    let val: Arc<dyn Any + Send + Sync> = Arc::new(42u64);
    noop.insert_any(FileId(1), 0, 0, Arc::clone(&val), 64);
    assert!(noop.get_any(FileId(1), 0, 0).is_none());
    noop.evict_file(FileId(1), &[(0, 0)]);
    noop.evict_all_of_file(FileId(1));
    assert!(noop.file_pool().is_none());
    let _ = noop.memory();

    // 2. CountingCache honors targeted `evict_file` and whole-file `evict_all_of_file` without
    //    disturbing other files.
    let c = CountingCache::default();
    c.insert_any(FileId(10), 0, 1, Arc::new(1u64), 32);
    c.insert_any(FileId(10), 64, 2, Arc::new(2u64), 32);
    c.insert_any(FileId(20), 0, 1, Arc::new(3u64), 32);
    assert!(c.get_any(FileId(10), 0, 1).is_some());
    assert!(c.get_any(FileId(10), 64, 2).is_some());
    assert!(c.get_any(FileId(20), 0, 1).is_some());

    c.evict_all_of_file(FileId(10));
    assert!(c.get_any(FileId(10), 0, 1).is_none());
    assert!(c.get_any(FileId(10), 64, 2).is_none());
    assert!(
        c.get_any(FileId(20), 0, 1).is_some(),
        "evict_all_of_file(10) must preserve FileId(20) entries"
    );
}

#[test]
#[allow(clippy::disallowed_methods)] // creates a temporary directory for StdVfs io_uring testing
fn segment_prefetch_blocks_and_multi_file_batch_match_under_std_and_sim_faults() {
    use crate::segment::SegmentDelta;
    use crate::segment::cache::SegmentFile;
    use crate::segment::json_bitmap::{
        JsonBitmapDelta, JsonBitmapSegmentReader, JsonKey, JsonRowChange, JsonSegmentExpect,
        PreparedJsonKeySet, flush_json_delta_to_segment,
    };
    use rizzdb_log::{SimBatchFaults, StdVfs};

    struct DirGuard(std::path::PathBuf);
    impl Drop for DirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    let run_on_vfs = |vfs: &dyn Vfs, label: &str| {
        let (def, positions) = test_index_def();
        let mut delta1 = BitmapDelta::empty(positions.len());
        let mut delta2 = BitmapDelta::empty(positions.len());
        // Insert enough distinct keys so multiple data blocks are emitted.
        for row_seq in 1..=800u64 {
            let key_i = Value::Int64(row_seq as i64);
            let s = format!("k_{row_seq:04}_padding_for_multiple_blocks");
            let key_s = Value::text(&s);
            let target = if row_seq <= 400 {
                &mut delta1
            } else {
                &mut delta2
            };
            target.apply_row_changes(
                Timestamp::new(10),
                &[BitmapRowChange {
                    row_seq,
                    old_codes: None,
                    new_codes: Some(vec![key_i, key_s]),
                }],
            );
        }
        let ref1 = flush_delta_to_segment(
            vfs,
            FileId(501),
            def.id,
            def.table,
            positions.clone(),
            &delta1,
            true,
            Timestamp::new(1),
            Timestamp::new(20),
        )
        .expect("flush bitmap seg 1");
        let ref2 = flush_delta_to_segment(
            vfs,
            FileId(502),
            def.id,
            def.table,
            positions.clone(),
            &delta2,
            true,
            Timestamp::new(1),
            Timestamp::new(20),
        )
        .expect("flush bitmap seg 2");

        let expect = BitmapSegmentExpect { def, positions };
        let cache: Arc<dyn SegmentCache> = Arc::new(CountingCache::default());
        let r1 =
            BitmapSegmentReader::open(vfs, &ref1, &expect, Arc::clone(&cache)).expect("open seg 1");
        let r2 =
            BitmapSegmentReader::open(vfs, &ref2, &expect, Arc::clone(&cache)).expect("open seg 2");

        // Exercise BitmapSegmentReader::prefetch_blocks (cold miss batch, then warm cache hit).
        let dir1: Vec<&_> = r1.blocks(1, Polarity::Add).iter().collect();
        assert!(!dir1.is_empty(), "{label}: expected bitmap data blocks");
        let prefetched = r1.prefetch_blocks(&dir1).expect("prefetch bitmap blocks");
        assert_eq!(prefetched.len(), dir1.len());
        for (entry, block) in dir1.iter().zip(prefetched.iter()) {
            let direct = r1
                .read_block_uncached(entry)
                .expect("uncached bitmap block");
            assert_eq!(
                block.entries, direct.entries,
                "{label}: bitmap block mismatch"
            );
        }
        // Second call hits cache for every block.
        let prefetched_warm = r1
            .prefetch_blocks(&dir1)
            .expect("warm prefetch bitmap blocks");
        assert_eq!(prefetched_warm.len(), dir1.len());

        // Exercise SegmentFile::read_many_files_into_slabs across both `.seg` files.
        let sf1 = SegmentFile::Owned(
            vfs.open_read(&file_name(ref1.file.id, FileKind::IndexSegment))
                .expect("open sf1"),
        );
        let sf2 = SegmentFile::Owned(
            vfs.open_read(&file_name(ref2.file.id, FileKind::IndexSegment))
                .expect("open sf2"),
        );
        let len1 = ref1.file.len.min(64) as usize;
        let len2 = ref2.file.len.min(64) as usize;
        let exp1 = sf1.read_at(0, len1, &cache.memory()).expect("read sf1");
        let exp2 = sf2.read_at(0, len2, &cache.memory()).expect("read sf2");
        let mut got: [Option<Vec<u8>>; 2] = [None, None];
        SegmentFile::read_many_files_into_slabs(
            &[(&sf1, 0, len1), (&sf2, 0, len2)],
            &cache.memory(),
            |idx, res| {
                got[idx] = Some(res.expect("multi-file seg batch").to_vec());
                std::ops::ControlFlow::Continue(())
            },
        )
        .expect("read_many_files_into_slabs");
        assert_eq!(
            got[0].as_deref(),
            Some(&*exp1),
            "{label}: sf1 batch mismatch"
        );
        assert_eq!(
            got[1].as_deref(),
            Some(&*exp2),
            "{label}: sf2 batch mismatch"
        );

        // Exercise JsonBitmapSegmentReader::prefetch_blocks.
        let mut jdelta = JsonBitmapDelta::empty();
        for row_id in 1..=200u64 {
            let mut ks = PreparedJsonKeySet::default();
            let val = format!("val_{row_id:03}_padding_json_block");
            ks.keys
                .push(JsonKey::scalar(format!("p{row_id:03}"), Value::text(&val)));
            jdelta.apply_row_change(
                Timestamp::new(12),
                &JsonRowChange {
                    row_id,
                    old: None,
                    new: Some(ks),
                },
            );
        }
        let jref = flush_json_delta_to_segment(
            vfs,
            FileId(503),
            IndexId::new(11),
            TableId::new(1),
            ColumnId::new(3),
            &jdelta,
            true,
            Timestamp::new(1),
            Timestamp::new(20),
        )
        .expect("flush json seg");
        let jexpect = JsonSegmentExpect {
            index: IndexId::new(11),
            table: TableId::new(1),
            column: ColumnId::new(3),
            is_base: true,
        };
        let jr = JsonBitmapSegmentReader::open(vfs, &jref, &jexpect, Arc::clone(&cache))
            .expect("open json seg");
        let jdir: Vec<&_> = jr.blocks(Polarity::Add).iter().collect();
        assert!(!jdir.is_empty(), "{label}: expected json bitmap blocks");
        let jpref = jr.prefetch_blocks(&jdir).expect("prefetch json blocks");
        for (entry, block) in jdir.iter().zip(jpref.iter()) {
            let direct = jr.read_block_uncached(entry).expect("uncached json block");
            assert_eq!(
                block.entries, direct.entries,
                "{label}: json block mismatch"
            );
        }
        let _ = r2;
    };

    // 1. SimVfs with aggressive IoBatch faults (reorder + short read + transient retry).
    let sim = SimVfs::new(0x5E6_BA7C);
    sim.set_batch_faults(SimBatchFaults {
        reorder: true,
        short_read_prob: 0.45,
        retry_prob: 0.35,
    });
    run_on_vfs(&sim, "SimVfs+SimBatchFaults");

    // 2. Real StdVfs (exercises Linux io_uring when available).
    let dir = std::env::temp_dir().join(format!(
        "rizzdb_seg_iobatch_test_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).expect("create tempdir");
    let _guard = DirGuard(dir.clone());
    let std_vfs = StdVfs::new(&dir).expect("open StdVfs");
    run_on_vfs(&std_vfs, "StdVfs");

    // 3. Pooled `SegmentFile::Pooled` via `FilePool`, plus mid-batch CRC corruption under
    //    `SimBatchFaults { reorder: true }` verifying error propagation and zero cache poisoning.
    let sim2 = Arc::new(SimVfs::new(0xC0C0_A001));
    sim2.set_batch_faults(SimBatchFaults {
        reorder: true,
        short_read_prob: 0.4,
        retry_prob: 0.3,
    });
    let (def, positions) = test_index_def();
    let mut delta = BitmapDelta::empty(positions.len());
    for row_seq in 1..=500u64 {
        let s = format!("pool_k_{row_seq:04}_padding_for_multiple_blocks");
        delta.apply_row_changes(
            Timestamp::new(10),
            &[BitmapRowChange {
                row_seq,
                old_codes: None,
                new_codes: Some(vec![Value::Int64(row_seq as i64), Value::text(&s)]),
            }],
        );
    }
    let seg_ref = flush_delta_to_segment(
        sim2.as_ref(),
        FileId(601),
        def.id,
        def.table,
        positions.clone(),
        &delta,
        true,
        Timestamp::new(1),
        Timestamp::new(20),
    )
    .expect("flush pooled seg");
    let pool = Arc::new(rizzdb_log::FilePool::new(
        Arc::clone(&sim2) as Arc<dyn Vfs>,
        4,
    ));
    let pooled_cache: Arc<dyn SegmentCache> = Arc::new(NoopSegmentCache::with_file_pool(
        rizzdb_core::MemoryManager::new(16 << 20),
        Arc::clone(&pool),
    ));
    let expect = BitmapSegmentExpect { def, positions };
    let pooled_reader =
        BitmapSegmentReader::open(sim2.as_ref(), &seg_ref, &expect, Arc::clone(&pooled_cache))
            .expect("open pooled seg");
    let pdir: Vec<&_> = pooled_reader.blocks(1, Polarity::Add).iter().collect();
    assert!(!pdir.is_empty());
    let loaded = pooled_reader
        .prefetch_blocks(&pdir)
        .expect("pooled prefetch_blocks");
    assert_eq!(loaded.len(), pdir.len());

    // Corrupt one data block payload byte in SimVfs and ensure `prefetch_blocks` returns an error
    // without inserting the corrupted block into cache.
    let seg_name = file_name(seg_ref.file.id, FileKind::IndexSegment);
    let victim = pdir[pdir.len() / 2];
    {
        let mut raw = sim2
            .open_read(&seg_name)
            .expect("open seg read")
            .read_at(0, seg_ref.file.len as usize)
            .expect("read seg bytes");
        raw[victim.offset as usize] ^= 0xFF;
        sim2.remove(&seg_name).expect("remove original seg");
        let mut f = sim2.create(&seg_name).expect("recreate corrupted seg");
        f.append(&raw).expect("write corrupted seg");
        f.sync().expect("sync corrupted seg");
    }

    let fresh_cache = Arc::new(CountingCache::default());
    let fresh_cache_dyn: Arc<dyn SegmentCache> = Arc::clone(&fresh_cache) as Arc<dyn SegmentCache>;
    let corrupt_reader = BitmapSegmentReader::open(
        sim2.as_ref(),
        &seg_ref,
        &expect,
        Arc::clone(&fresh_cache_dyn),
    )
    .expect("open corrupt seg");
    let cdir: Vec<&_> = corrupt_reader.blocks(1, Polarity::Add).iter().collect();
    let err = corrupt_reader
        .prefetch_blocks(&cdir)
        .expect_err("corrupted block must fail prefetch_blocks");
    assert!(
        matches!(err, rizzdb_core::Error::CheckpointCorrupted(_)),
        "expected CheckpointCorrupted, got {err:?}"
    );
    assert!(
        fresh_cache
            .get_any(seg_ref.file.id, victim.offset, 0)
            .is_none(),
        "corrupted block must never be cached"
    );
}

/// Recomputes `meta_crc` and `footer_crc` on an edited `.seg` byte buffer and writes it to `vfs`,
/// returning an updated [`IndexSegmentRef`] whose container envelope is valid so only semantic
/// block verification can detect the injected corruption.
fn rewrite_seg_recomputing_footer(
    vfs: &dyn Vfs,
    seg_ref: &rizzdb_log::manifest::IndexSegmentRef,
    mut raw: Vec<u8>,
) -> rizzdb_log::manifest::IndexSegmentRef {
    use rizzdb_log::crc32c;

    let flen = raw.len();
    let footer_off = flen - super::container::FOOTER_LEN;
    let meta_off =
        u64::from_le_bytes(raw[footer_off..footer_off + 8].try_into().expect("8")) as usize;
    let meta_len =
        u32::from_le_bytes(raw[footer_off + 8..footer_off + 12].try_into().expect("4")) as usize;
    let new_meta_crc = crc32c(&raw[meta_off..meta_off + meta_len]);
    raw[footer_off + 12..footer_off + 16].copy_from_slice(&new_meta_crc.to_le_bytes());
    let new_footer_crc = crc32c(&raw[footer_off..flen - 4]);
    raw[flen - 4..flen].copy_from_slice(&new_footer_crc.to_le_bytes());

    let fname = file_name(seg_ref.file.id, FileKind::IndexSegment);
    let _ = vfs.remove(&fname);
    let mut f = vfs.create(&fname).expect("recreate seg");
    f.append(&raw).expect("write seg");
    f.sync().expect("sync seg");

    let mut updated = *seg_ref;
    updated.file.len = raw.len() as u64;
    updated.file.footer_crc = new_footer_crc;
    updated
}

#[test]
fn bitmap_verifier_rejects_corrupt_level_tree_bands_domain_and_totals_with_valid_crcs() {
    use super::SegmentDelta as _;
    use rizzdb_core::{Bands, BitmapColumn, IndexKind};
    use rizzdb_log::crc32c;

    let vfs = SimVfs::new(0xB17_0001);
    let cache: Arc<dyn SegmentCache> = Arc::new(NoopSegmentCache::unlimited());

    // 1. Build a multi-block Bitmap base segment with level_trees (pos 0) + BANDS (pos 1).
    let bands = Bands::new(
        DataType::Int64,
        vec![Value::Int64(10), Value::Int64(20), Value::Int64(30)],
    )
    .expect("valid bands");
    let def = IndexDef {
        id: IndexId::new(11),
        name: "bm_verify".to_owned(),
        table: TableId::new(1),
        kind: IndexKind::Bitmap {
            columns: vec![
                BitmapColumn::plain(ColumnId::new(0)),
                BitmapColumn {
                    column: ColumnId::new(1),
                    bands: Some(bands.clone()),
                },
            ],
        },
    };
    let positions = vec![
        PositionHeader {
            column: ColumnId::new(0),
            data_type: DataType::Int64,
            bands: None,
        },
        PositionHeader {
            column: ColumnId::new(1),
            data_type: DataType::Int64,
            bands: Some(bands),
        },
    ];
    let mut delta = BitmapDelta::empty(2);
    // Enough distinct keys so pos 0 produces >= 2 blocks and a level_tree node.
    for row in 0..4_500u64 {
        let key = Value::Int64((row % 1_500) as i64);
        let band = Value::Int64((row % 4) as i64);
        delta.apply_row_changes(
            Timestamp::new(1),
            &[BitmapRowChange {
                row_seq: row,
                old_codes: None,
                new_codes: Some(vec![key, band]),
            }],
        );
    }
    let seg_ref = flush_delta_to_segment(
        &vfs,
        FileId(1),
        def.id,
        def.table,
        positions.clone(),
        &delta,
        true,
        Timestamp::ZERO,
        Timestamp::ZERO,
    )
    .expect("flush bitmap seg");
    let expect = BitmapSegmentExpect {
        def: def.clone(),
        positions: positions.clone(),
    };
    let reader =
        BitmapSegmentReader::open(&vfs, &seg_ref, &expect, Arc::clone(&cache)).expect("open");
    reader
        .verify_all_blocks()
        .expect("clean bitmap segment verifies");
    let level0 = reader.level_trees(0);
    assert!(
        !level0.is_empty(),
        "expected non-empty level_trees on pos 0"
    );
    let node = level0[0][0].clone();
    let orig_lvl = reader
        .read_level_node_uncached(&node)
        .expect("read level node");
    drop(reader);

    // Subtest A: Swap one RowId inside level_trees[0][0] (preserving exact row_count and valid
    // block CRC) — open + read_level_node_uncached succeed, verify_all_blocks MUST fail!
    let fname = file_name(seg_ref.file.id, FileKind::IndexSegment);
    let orig_bytes = vfs.open_read(&fname).unwrap().read_all().unwrap();
    {
        let mut swapped = orig_lvl.bitmap.clone();
        let victim_row = swapped.iter().next().expect("non-empty level bitmap");
        let mut victim_bm = Candidates::new();
        victim_bm.insert(victim_row);
        swapped.and_not_assign(&victim_bm);
        // Pick a row in the same 16-bit container that is NOT present in this node.
        let replacement = (0..65_535u64)
            .find(|&r| r != victim_row && !swapped.contains(r))
            .expect("spare row id");
        swapped.insert(replacement);
        assert_eq!(swapped.len(), node.row_count);

        let mut w = rizzdb_log::codec::Writer::new();
        super::container::put_candidates(&mut w, &swapped);
        let new_payload = w.into_bytes();
        let new_crc = crc32c(&new_payload);

        assert_eq!(
            new_payload.len(),
            node.len as usize,
            "same-container RowId swap must keep level node byte length identical"
        );
        let mut bad = orig_bytes.clone();
        let off = node.offset as usize;
        bad[off..off + new_payload.len()].copy_from_slice(&new_payload);
        bad[off + new_payload.len()..off + new_payload.len() + 4]
            .copy_from_slice(&new_crc.to_le_bytes());

        let bad_ref = rewrite_seg_recomputing_footer(&vfs, &seg_ref, bad);
        let bad_reader =
            BitmapSegmentReader::open(&vfs, &bad_ref, &expect, Arc::clone(&cache)).expect("open");
        // Individual block read still passes (CRC + row_count match!).
        bad_reader
            .read_level_node_uncached(&bad_reader.level_trees(0)[0][0])
            .expect("level node CRC and row_count still valid");
        let err = bad_reader
            .verify_all_blocks()
            .expect_err("swapped level_tree bitmap must fail verify_all_blocks");
        assert!(
            matches!(err, rizzdb_core::Error::CheckpointCorrupted(_)),
            "expected CheckpointCorrupted, got {err:?}"
        );
    }

    // Subtest B: Tamper `add_distinct_values` in metadata with recomputed meta/footer CRCs.
    {
        let mut bad = orig_bytes.clone();
        let flen = bad.len();
        let footer_off = flen - super::container::FOOTER_LEN;
        let meta_off =
            u64::from_le_bytes(bad[footer_off..footer_off + 8].try_into().unwrap()) as usize;
        let meta_len =
            u32::from_le_bytes(bad[footer_off + 8..footer_off + 12].try_into().unwrap()) as usize;
        let want_distinct = 1_500u64.to_le_bytes();
        let rel = bad[meta_off..meta_off + meta_len]
            .windows(8)
            .position(|w| w == want_distinct)
            .expect("find add_distinct_values=1500 in meta");
        let tampered = 1_501u64.to_le_bytes();
        bad[meta_off + rel..meta_off + rel + 8].copy_from_slice(&tampered);
        let bad_ref = rewrite_seg_recomputing_footer(&vfs, &seg_ref, bad);
        let bad_reader =
            BitmapSegmentReader::open(&vfs, &bad_ref, &expect, Arc::clone(&cache)).expect("open");
        let err = bad_reader
            .verify_all_blocks()
            .expect_err("tampered add_distinct_values must fail verify_all_blocks");
        assert!(
            matches!(err, rizzdb_core::Error::CheckpointCorrupted(_)),
            "expected CheckpointCorrupted, got {err:?}"
        );
    }

    // Subtest C: Out-of-domain BANDS key (band 9 when bounds.len() == 3 -> valid 0..=3).
    {
        let mut bad_delta = BitmapDelta::empty(2);
        bad_delta.apply_row_changes(
            Timestamp::new(1),
            &[BitmapRowChange {
                row_seq: 7,
                old_codes: None,
                new_codes: Some(vec![Value::Int64(1), Value::Int64(9)]),
            }],
        );
        let bad_ref = flush_delta_to_segment(
            &vfs,
            FileId(2),
            def.id,
            def.table,
            positions,
            &bad_delta,
            true,
            Timestamp::ZERO,
            Timestamp::ZERO,
        )
        .expect("write out-of-domain BANDS seg");
        let bad_reader =
            BitmapSegmentReader::open(&vfs, &bad_ref, &expect, Arc::clone(&cache)).expect("open");
        let err = bad_reader
            .verify_all_blocks()
            .expect_err("out-of-domain BANDS key must fail verify_all_blocks");
        assert!(
            matches!(err, rizzdb_core::Error::CheckpointCorrupted(_)),
            "expected CheckpointCorrupted, got {err:?}"
        );
    }
}

#[test]
fn json_bitmap_verifier_rejects_corrupt_type_mask_and_counts_with_valid_crcs() {
    use super::json_bitmap::{
        JsonBitmapDelta, JsonBitmapSegmentReader, JsonRowChange, JsonSegmentExpect,
        PreparedJsonKeySet, flush_json_delta_to_segment,
    };
    use rizzdb_core::Json;

    let vfs = SimVfs::new(0x1504_0002);
    let cache: Arc<dyn SegmentCache> = Arc::new(NoopSegmentCache::unlimited());
    let mut delta = JsonBitmapDelta::empty();
    for r in 0..10u64 {
        let j = Json::parse(&format!(r#"{{"status":"ok","count":{r}}}"#)).expect("valid json");
        let keys = PreparedJsonKeySet::from_json(Some(&j));
        delta.apply_row_change(
            Timestamp::new(1),
            &JsonRowChange {
                row_id: r,
                old: None,
                new: Some(keys),
            },
        );
    }
    let seg_ref = flush_json_delta_to_segment(
        &vfs,
        FileId(10),
        IndexId::new(22),
        TableId::new(1),
        ColumnId::new(0),
        &delta,
        true,
        Timestamp::ZERO,
        Timestamp::ZERO,
    )
    .expect("flush json seg");
    let expect = JsonSegmentExpect {
        index: IndexId::new(22),
        table: TableId::new(1),
        column: ColumnId::new(0),
        is_base: true,
    };
    let reader =
        JsonBitmapSegmentReader::open(&vfs, &seg_ref, &expect, Arc::clone(&cache)).expect("open");
    reader.verify_all_blocks().expect("clean json seg verifies");
    let orig_mask = reader.meta().add_blocks[0].type_mask;
    assert_ne!(orig_mask, 0);
    drop(reader);

    let fname = file_name(seg_ref.file.id, FileKind::IndexSegment);
    let orig = vfs.open_read(&fname).unwrap().read_all().unwrap();
    let flen = orig.len();
    let footer_off = flen - super::container::FOOTER_LEN;
    let meta_off =
        u64::from_le_bytes(orig[footer_off..footer_off + 8].try_into().unwrap()) as usize;
    let meta_len =
        u32::from_le_bytes(orig[footer_off + 8..footer_off + 12].try_into().unwrap()) as usize;

    // 1. Corrupt `path_count` (at fixed offset right after header + column + ts_range).
    let path_count_off = meta_off
        + super::container::SEG_META_HEADER_LEN
        + 2
        + super::container::SEG_META_TS_RANGE_LEN;
    assert_eq!(
        u64::from_le_bytes(orig[path_count_off..path_count_off + 8].try_into().unwrap()),
        2
    );
    {
        let mut bad = orig.clone();
        bad[path_count_off..path_count_off + 8].copy_from_slice(&99u64.to_le_bytes());
        let bad_ref = rewrite_seg_recomputing_footer(&vfs, &seg_ref, bad);
        let r = JsonBitmapSegmentReader::open(&vfs, &bad_ref, &expect, Arc::clone(&cache))
            .expect("open");
        let err = r
            .verify_all_blocks()
            .expect_err("tampered path_count must fail");
        assert!(matches!(err, rizzdb_core::Error::CheckpointCorrupted(_)));
    }

    // 2. Corrupt `value_count` (immediately after `path_count`).
    {
        let mut bad = orig.clone();
        let vc_off = path_count_off + 8;
        bad[vc_off..vc_off + 8].copy_from_slice(&999u64.to_le_bytes());
        let bad_ref = rewrite_seg_recomputing_footer(&vfs, &seg_ref, bad);
        let r = JsonBitmapSegmentReader::open(&vfs, &bad_ref, &expect, Arc::clone(&cache))
            .expect("open");
        let err = r
            .verify_all_blocks()
            .expect_err("tampered value_count must fail");
        assert!(matches!(err, rizzdb_core::Error::CheckpointCorrupted(_)));
    }

    // 3. Corrupt `add_blocks[0].type_mask` (tail of the block directory entry:
    //    `type_mask: u8 | entry_count: u32 | row_sum: u64` right before `del_blocks` count=0 u32).
    {
        let mut bad = orig.clone();
        // `del_blocks` count is the last 4 bytes of metadata (u32 = 0); before it is `row_sum`
        // (8B), `entry_count` (4B), `type_mask` (1B).
        let mask_off = meta_off + meta_len - 4 - 8 - 4 - 1;
        assert_eq!(bad[mask_off], orig_mask);
        bad[mask_off] ^= 0xFF;
        let bad_ref = rewrite_seg_recomputing_footer(&vfs, &seg_ref, bad);
        let r = JsonBitmapSegmentReader::open(&vfs, &bad_ref, &expect, Arc::clone(&cache))
            .expect("open");
        let err = r
            .verify_all_blocks()
            .expect_err("tampered type_mask must fail");
        assert!(matches!(err, rizzdb_core::Error::CheckpointCorrupted(_)));
    }
}

#[test]
fn fts_verifier_rejects_semantic_corruptions_and_isolates_memory_class() {
    use super::fulltext::format::FtsAllRef;
    use super::fulltext::{
        FtsDelta, FtsRowChange, FtsSegmentExpect, FtsSegmentReader,
        decode_positions64_blob_metered, decode_posting64_blob_in, flush_fts_delta_to_segment,
    };
    use crate::fts::{FtsInsertScratch, PreparedFtsDoc, encode_uvarint, encode_uvarint64};
    use rizzdb_core::{MemoryClass, MemoryManager, MemoryShares};
    use rizzdb_log::crc32c;

    let vfs = SimVfs::new(0xF75_0003);
    let idx = IndexId::new(33);
    let tbl = TableId::new(1);
    let cols = vec![ColumnId::new(0), ColumnId::new(1)];
    let mut delta = FtsDelta::empty();
    let mut scratch = FtsInsertScratch::default();
    // 140 contiguous docs -> Dense doc_len block with 2 WAND sub-blocks (128 + 12).
    for d in 0..140u64 {
        let title = if d % 2 == 0 { "rust guide" } else { "alpha" };
        let body = format!("rust rust database engine doc{d}");
        let doc = PreparedFtsDoc::from_text(title, &body, &mut scratch);
        delta.apply_row_change(
            Timestamp::new(1),
            &FtsRowChange {
                row_id: d,
                old_doc_len: None,
                new_doc: Some(doc),
            },
        );
    }
    let seg_ref = flush_fts_delta_to_segment(
        &vfs,
        FileId(20),
        idx,
        tbl,
        &cols,
        &delta,
        true,
        Timestamp::ZERO,
        Timestamp::ZERO,
    )
    .expect("flush fts seg");
    let expect = FtsSegmentExpect {
        index: idx,
        table: tbl,
        columns: cols,
        is_base: true,
    };

    // 1. MemoryClass isolation: open_in + verify_all_blocks MUST succeed with Query=0, Cache=0,
    //    and MaintenanceRecovery sufficient, proving zero leakage to Query or Cache!
    let isolated_shares = MemoryShares::from_budget(4 << 20)
        .with_query(0)
        .with_cache(0);
    let isolated_mem = MemoryManager::with_shares(4 << 20, isolated_shares);
    let isolated_cache: Arc<dyn SegmentCache> =
        Arc::new(NoopSegmentCache::new(Arc::clone(&isolated_mem)));
    let iso_reader = FtsSegmentReader::open_in(
        &vfs,
        &seg_ref,
        &expect,
        isolated_cache,
        MemoryClass::MaintenanceRecovery,
    )
    .expect("FtsSegmentReader::open_in(MaintenanceRecovery) must succeed with Query=0, Cache=0");
    iso_reader
        .verify_all_blocks()
        .expect("FtsSegmentReader::verify_all_blocks must succeed with Query=0, Cache=0");
    assert_eq!(isolated_mem.used(MemoryClass::Query), 0);
    assert_eq!(isolated_mem.used(MemoryClass::Cache), 0);

    let dl_ref = iso_reader.meta().doc_len_dir[0];
    let orig_global_min_dl = iso_reader.meta().global_min_dl;
    let orig_bloom = iso_reader.meta().dict_dir[0].bloom.0;
    drop(iso_reader);

    let unlimited: Arc<dyn SegmentCache> = Arc::new(NoopSegmentCache::unlimited());
    let clean_reader =
        FtsSegmentReader::open(&vfs, &seg_ref, &expect, Arc::clone(&unlimited)).expect("open");
    let (rust_dict_ref, rust_entry) = (0..clean_reader.meta().dict_dir.len())
        .find_map(|bi| {
            let e = clean_reader
                .read_dict_block_uncached(bi)
                .ok()?
                .into_iter()
                .find(|e| e.term.as_ref() == "rust")?;
            Some((clean_reader.meta().dict_dir[bi].clone(), e))
        })
        .expect("find 'rust' term");
    drop(clean_reader);

    let fname = file_name(seg_ref.file.id, FileKind::IndexSegment);
    let orig = vfs.open_read(&fname).unwrap().read_all().unwrap();
    let flen = orig.len();
    let footer_off = flen - super::container::FOOTER_LEN;
    let meta_off =
        u64::from_le_bytes(orig[footer_off..footer_off + 8].try_into().unwrap()) as usize;
    let meta_len =
        u32::from_le_bytes(orig[footer_off + 8..footer_off + 12].try_into().unwrap()) as usize;

    // 1b. Corrupt `max_tf` on `rust` inside its dict block (with recomputed block CRC) -> rejected.
    if let FtsAllRef::Range { max_tf, offset, .. } = rust_entry.all {
        let mut bad = orig.clone();
        let doff = rust_dict_ref.block_off as usize;
        let dlen = rust_dict_ref.block_len as usize;
        // Locate `[max_tf: u16][offset: u64]` inside the dict block containing `rust`.
        let mut pat = Vec::with_capacity(10);
        pat.extend_from_slice(&max_tf.to_le_bytes());
        pat.extend_from_slice(&offset.to_le_bytes());
        let rel = bad[doff..doff + dlen - 4]
            .windows(pat.len())
            .position(|w| w == pat.as_slice())
            .expect("locate [max_tf][offset] in dict block");
        bad[doff + rel..doff + rel + 2].copy_from_slice(&max_tf.wrapping_add(1).to_le_bytes());
        let new_crc = crc32c(&bad[doff..doff + dlen - 4]);
        bad[doff + dlen - 4..doff + dlen].copy_from_slice(&new_crc.to_le_bytes());
        let bad_ref = rewrite_seg_recomputing_footer(&vfs, &seg_ref, bad);
        let r = FtsSegmentReader::open(&vfs, &bad_ref, &expect, Arc::clone(&unlimited)).unwrap();
        let err = r
            .verify_all_blocks()
            .expect_err("corrupt all max_tf must fail verify_all_blocks");
        assert!(
            matches!(err, rizzdb_core::Error::StorageCorrupted(_)),
            "expected StorageCorrupted, got {err:?}"
        );
    } else {
        panic!("expected FtsAllRef::Range for 'rust'");
    }

    // 2. Corrupt `sub_min_dl[0]` inside dense doc_len block (with recomputed block CRC).
    {
        let mut bad = orig.clone();
        let off = dl_ref.block_off as usize;
        let blen = dl_ref.block_len as usize;
        // Dense doc_len layout: kind(1) + first_doc_id(8) + count(4) + count*2 + n_sub(2) + sub_min_dl(n_sub*2) + crc(4)
        let sub0_off = off + 1 + 8 + 4 + (dl_ref.count as usize) * 2 + 2;
        bad[sub0_off..sub0_off + 2].copy_from_slice(&1u16.to_le_bytes());
        let new_crc = crc32c(&bad[off..off + blen - 4]);
        bad[off + blen - 4..off + blen].copy_from_slice(&new_crc.to_le_bytes());
        let bad_ref = rewrite_seg_recomputing_footer(&vfs, &seg_ref, bad);
        let r = FtsSegmentReader::open(&vfs, &bad_ref, &expect, Arc::clone(&unlimited)).unwrap();
        let err = r
            .verify_all_blocks()
            .expect_err("corrupt sub_min_dl must fail verify_all_blocks");
        assert!(
            matches!(err, rizzdb_core::Error::StorageCorrupted(_)),
            "expected StorageCorrupted, got {err:?}"
        );
    }

    // 3. Corrupt `global_min_dl` in metadata (with recomputed meta + footer CRCs).
    {
        let mut bad = orig.clone();
        // Fixed meta offset: header + ts_range + col_count(4) + 2*col(8) + row_entries(8) + doc_count(8) + total_dl(8) + vocab_size(8)
        let gmd_off = meta_off
            + super::container::SEG_META_HEADER_LEN
            + super::container::SEG_META_TS_RANGE_LEN
            + 4
            + 8
            + 8
            + 8
            + 8
            + 8;
        assert_eq!(
            u16::from_le_bytes(bad[gmd_off..gmd_off + 2].try_into().unwrap()),
            orig_global_min_dl
        );
        bad[gmd_off..gmd_off + 2]
            .copy_from_slice(&orig_global_min_dl.wrapping_add(1).to_le_bytes());
        let bad_ref = rewrite_seg_recomputing_footer(&vfs, &seg_ref, bad);
        let r = FtsSegmentReader::open(&vfs, &bad_ref, &expect, Arc::clone(&unlimited)).unwrap();
        let err = r
            .verify_all_blocks()
            .expect_err("corrupt global_min_dl must fail verify_all_blocks");
        assert!(
            matches!(err, rizzdb_core::Error::StorageCorrupted(_)),
            "expected StorageCorrupted, got {err:?}"
        );
    }

    // 4. Corrupt `dict_dir[0].bloom` in metadata (with recomputed meta + footer CRCs).
    {
        let mut bad = orig.clone();
        let rel = bad[meta_off..meta_off + meta_len]
            .windows(orig_bloom.len())
            .position(|w| w == orig_bloom)
            .expect("find dict_dir[0].bloom in meta");
        bad[meta_off + rel] ^= 0x01;
        let bad_ref = rewrite_seg_recomputing_footer(&vfs, &seg_ref, bad);
        let r = FtsSegmentReader::open(&vfs, &bad_ref, &expect, Arc::clone(&unlimited)).unwrap();
        let err = r
            .verify_all_blocks()
            .expect_err("corrupt dict_dir bloom must fail verify_all_blocks");
        assert!(
            matches!(err, rizzdb_core::Error::StorageCorrupted(_)),
            "expected StorageCorrupted, got {err:?}"
        );
    }

    // 5. Corrupt `positions` blob (valid CRC, swapped doc_id) -> `verify_against_posting` rejects.
    if let FtsAllRef::Range {
        pos_offset,
        pos_len,
        ..
    } = rust_entry.all
    {
        let mut bad = orig.clone();
        let poff = pos_offset as usize;
        let plen = pos_len as usize;
        // Increment the first doc_id delta (originally 0 -> 1), shifting every doc_id by +1 while
        // preserving exact byte length and valid CRC!
        let mut cur = poff;
        let _n_docs = crate::fts::decode_uvarint(&bad, &mut cur).unwrap();
        assert_eq!(bad[cur], 0, "first doc_id delta should be 0");
        bad[cur] = 1;
        let new_crc = crc32c(&bad[poff..poff + plen - 4]);
        bad[poff + plen - 4..poff + plen].copy_from_slice(&new_crc.to_le_bytes());
        let bad_ref = rewrite_seg_recomputing_footer(&vfs, &seg_ref, bad);
        let r = FtsSegmentReader::open(&vfs, &bad_ref, &expect, Arc::clone(&unlimited)).unwrap();
        let err = r
            .verify_all_blocks()
            .expect_err("positions doc_id mismatch must fail verify_all_blocks");
        assert!(
            matches!(err, rizzdb_core::Error::StorageCorrupted(_)),
            "expected StorageCorrupted, got {err:?}"
        );
    }

    // 6. Direct blob decoder invariants: `extra_tf` doc absent from `bm`, `n_pos == 0`, and
    //    duplicate positions (`pd == 0`) — all with valid CRCs.
    let mem = MemoryManager::unlimited();
    {
        // extra_tf doc_id 99 absent from bm {1, 2}
        let mut bm = Candidates::new();
        bm.insert(1);
        bm.insert(2);
        let mut body = Vec::new();
        encode_uvarint(1, &mut body); // 1 chunk
        encode_uvarint64(0, &mut body); // hi = 0
        let mut rb_bytes = Vec::new();
        bm.chunks()
            .next()
            .unwrap()
            .1
            .serialize_into(&mut rb_bytes)
            .unwrap();
        encode_uvarint(rb_bytes.len() as u32, &mut body);
        body.extend_from_slice(&rb_bytes);
        encode_uvarint(1, &mut body); // 1 extra_tf entry
        encode_uvarint64(99, &mut body); // doc_id = 99 (NOT in bm!)
        encode_uvarint(1, &mut body); // tf = 3
        let crc = crc32c(&body);
        body.extend_from_slice(&crc.to_le_bytes());
        let err =
            decode_posting64_blob_in("extra.seg", &body, &mem, MemoryClass::MaintenanceRecovery)
                .expect_err("extra_tf doc_id absent from bm must fail");
        assert!(
            matches!(
                err,
                rizzdb_core::Error::StorageCorrupted(_)
                    | rizzdb_core::Error::CheckpointCorrupted(_)
            ),
            "expected corruption error, got {err:?}"
        );
    }
    {
        // n_pos == 0
        let mut body = Vec::new();
        encode_uvarint(1, &mut body); // 1 doc
        encode_uvarint64(5, &mut body); // doc_id = 5
        encode_uvarint(0, &mut body); // n_pos = 0 (invalid!)
        let crc = crc32c(&body);
        body.extend_from_slice(&crc.to_le_bytes());
        let err = decode_positions64_blob_metered("zero_pos.seg", &body, &mem, MemoryClass::Query)
            .expect_err("n_pos == 0 must fail");
        assert!(
            matches!(
                err,
                rizzdb_core::Error::StorageCorrupted(_)
                    | rizzdb_core::Error::CheckpointCorrupted(_)
            ),
            "expected corruption error, got {err:?}"
        );
    }
    {
        // duplicate position (pd == 0 on j == 1)
        let mut body = Vec::new();
        encode_uvarint(1, &mut body); // 1 doc
        encode_uvarint64(5, &mut body); // doc_id = 5
        encode_uvarint(2, &mut body); // n_pos = 2
        encode_uvarint(4, &mut body); // pos[0] = 4
        encode_uvarint(0, &mut body); // pd = 0 -> duplicate pos 4!
        let crc = crc32c(&body);
        body.extend_from_slice(&crc.to_le_bytes());
        let err = decode_positions64_blob_metered("dup_pos.seg", &body, &mem, MemoryClass::Query)
            .expect_err("duplicate position delta 0 must fail");
        assert!(
            matches!(
                err,
                rizzdb_core::Error::StorageCorrupted(_)
                    | rizzdb_core::Error::CheckpointCorrupted(_)
            ),
            "expected corruption error, got {err:?}"
        );
    }
}
