//! Unit and property tests for segmented bitmap indexes (`ADR-0083`).

use std::any::Any;
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};

use proptest::prelude::*;
use rizzdb_core::{
    BitmapColumn, ColumnId, DataType, IndexDef, IndexId, IndexKind, TableId, Timestamp, Value,
};
use rizzdb_log::files::{FileId, FileKind, file_name};
use rizzdb_log::{SimVfs, Vfs};

use crate::file::PositionHeader;
use crate::pbitmap::{Candidates, DenseCandidates};
use crate::segment::bitmap::{BitmapSegmentExpect, BitmapSegmentReader, Polarity};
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

type CacheEntries = HashMap<(FileId, u64, u32), Arc<dyn Any + Send + Sync>>;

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
        let res = BitmapSegmentReader::open(&vfs, &bad_ref, &expect, Arc::new(NoopSegmentCache));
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
                let actual_counts = snap.clean_value_counts(pos, None, &Candidates::new()).unwrap();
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
                let actual_even = snap.clean_value_counts(pos, Some(&dense), &Candidates::new()).unwrap();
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
                    let target = if pos == 0 { Value::Int64(0) } else { Value::Text("b0".into()) };
                    let cands = snap.condition_candidates(pos, std::slice::from_ref(&target), read_ts).unwrap();
                    for (&row, vals) in past_truth {
                        if vals[pos] == target {
                            prop_assert!(cands.contains(row));
                        }
                    }
                }
            }
        }
    }
}
