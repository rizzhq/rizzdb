//! Phase 25a item A6a: the table-columns scan over run format 2 (test plan "Scan"; exit 2).
//! Every test compares the scan with two oracles at its snapshots: the Phase 15 merge
//! (`merge_all`) and a row scan (the reference authority fed the same history, and the LSM's own
//! `LsmRowScan`). The counter tests pin each path (skip, excluded slice, bulk, local, merge) on
//! constructed roots, so that a path that misroutes a sequence changes a count.

use std::ops::Bound;

use nexdb_core::ValueRange;

use super::*;
use crate::table::{Projection, RowIdRange};

/// A column-primary fixture with groups closing at `target` entries and continuing at `max`,
/// memtables that never freeze on their own.
fn fixture(target: usize, max: usize) -> (Fixture, RefAuthority) {
    let config = LsmConfig {
        group_entries: [target, target],
        group_bytes: [1 << 20, 1 << 20],
        max_group_entries: max,
        ..roomy()
    };
    let f = Fixture::with_def(
        config,
        TableDef {
            storage: TableStorage::Column,
            ..def()
        },
    );
    let reference = RefAuthority::new(def(), ts(0), 0, f.locks.clone()).with_batch(3);
    (f, reference)
}

/// A history driver over a fixture and its reference.
struct H {
    f: Fixture,
    r: RefAuthority,
    now: u64,
}

impl H {
    fn new(target: usize, max: usize) -> Self {
        let (f, r) = fixture(target, max);
        // The table's manifest entry (compactions need one).
        f.checkpoint(0);
        Self { f, r, now: 0 }
    }

    /// One commit of `muts` at the next timestamp; returns it.
    fn commit(&mut self, mut muts: Vec<RowMutation>) -> Timestamp {
        self.now += 1;
        muts.sort_by_key(|m| m.row_id);
        commit(&[&self.f.lsm, &self.r], &self.r, ts(self.now), &muts);
        ts(self.now)
    }

    /// A new sequence on both authorities.
    fn sequence(&self) -> u64 {
        let s = self.r.allocate_sequence();
        assert_eq!(self.f.lsm.allocate_sequence(), s);
        s
    }

    /// Inserts rows `k` (values `row(k, k)`) in one commit; returns their sequences.
    fn insert(&mut self, keys: impl IntoIterator<Item = i64>) -> Vec<u64> {
        let mut muts = Vec::new();
        let mut seqs = Vec::new();
        for k in keys {
            let s = self.sequence();
            seqs.push(s);
            muts.push(put(s, row(k, u64::try_from(k).unwrap())));
        }
        self.commit(muts);
        seqs
    }

    /// Freezes and flushes every memtable.
    fn flush(&self) {
        self.f.lsm.freeze();
        while self.f.lsm.flush_oldest(&self.f.manifest).unwrap() {}
    }

    /// Flushes, then compacts level 0 into level 1.
    fn compact(&self) {
        self.flush();
        while self
            .f
            .lsm
            .compact_level0(Tree::Rows, &self.f.manifest)
            .unwrap()
        {}
    }
}

/// One chunk's shape: its rows, `examined_through`, `more`.
type Shape = (usize, Option<RowId>, bool);

/// The scan's rows and chunk shapes at `t` (`oracle`: the Phase 15 merge).
fn scan(
    f: &Fixture,
    t: Timestamp,
    columns: &[ColumnId],
    filter: Option<&ValueRange>,
    max: usize,
    oracle: bool,
) -> (Vec<(RowId, Vec<Value>)>, Vec<Shape>) {
    let run = || {
        let projection = Projection::Columns {
            def: &f.def,
            columns,
        };
        let mut s = f
            .lsm
            .scan(t, RowIdRange::all(), projection, filter)
            .unwrap();
        let mut rows = Vec::new();
        let mut shapes = Vec::new();
        loop {
            let chunk = s.next_chunk(max).unwrap();
            let batch = chunk.fetched.into_batch().unwrap();
            let r = batch.rows();
            assert!(r.len() <= max, "a chunk returns at most max rows");
            shapes.push((r.len(), chunk.examined_through, chunk.more));
            rows.extend(r);
            if !chunk.more {
                return (rows, shapes);
            }
        }
    };
    if oracle {
        super::with_merge_all_scan(run)
    } else {
        run()
    }
}

/// The row oracle: the reference's rows at `t`, projected and filtered.
fn want(
    r: &RefAuthority,
    t: Timestamp,
    columns: &[ColumnId],
    filter: Option<&ValueRange>,
) -> Vec<(RowId, Vec<Value>)> {
    crate::table::read_all(r, t, WORK_BOUND)
        .unwrap()
        .into_iter()
        .filter(|(_, row)| filter.is_none_or(|f| f.matches(&row.values()[f.column.index()])))
        .map(|(id, row)| {
            (
                id,
                columns
                    .iter()
                    .map(|c| row.values()[c.index()].clone())
                    .collect(),
            )
        })
        .collect()
}

/// The amended `ChunkedRead` contract: the last chunk alone has `more = false`, and every
/// `examined_through` is a valid overlay point (non-decreasing, at or above every row returned
/// so far, below every row returned later).
fn assert_contract(rows: &[(RowId, Vec<Value>)], shapes: &[Shape], what: &str) {
    let (last, earlier) = shapes.split_last().expect("a chunk");
    assert!(!last.2, "{what}: the last chunk ends the scan");
    assert!(
        earlier.iter().all(|s| s.2),
        "{what}: earlier chunks have more"
    );
    let mut emitted = 0;
    let mut prev: Option<RowId> = None;
    for (n, through, _) in shapes {
        emitted += n;
        if let Some(t) = through {
            assert!(
                prev.is_none_or(|p| p <= *t),
                "{what}: examined_through decreases"
            );
            if emitted > 0 {
                assert!(
                    rows[emitted - 1].0 <= *t,
                    "{what}: a row above examined_through"
                );
            }
            if emitted < rows.len() {
                assert!(rows[emitted].0 > *t, "{what}: a later row at or below it");
            }
            prev = Some(*t);
        } else {
            assert_eq!(*n, 0, "{what}: rows without an examined_through");
        }
    }
}

/// The filters the checks run: none, a key range, an empty key range, a text range.
fn filters() -> Vec<Option<ValueRange>> {
    vec![
        None,
        Some(ValueRange {
            column: ColumnId::ZERO,
            lower: Bound::Included(Value::Int64(5)),
            upper: Bound::Excluded(Value::Int64(40)),
        }),
        Some(ValueRange {
            column: ColumnId::ZERO,
            lower: Bound::Included(Value::Int64(1_000_000)),
            upper: Bound::Unbounded,
        }),
        Some(ValueRange {
            column: ColumnId::new(1),
            lower: Bound::Included(Value::text("xxxx")),
            upper: Bound::Unbounded,
        }),
    ]
}

/// The scan equals both oracles at `t` for every column set, filter and chunk size, and keeps
/// the chunk contract.
fn assert_scans_equal(h: &H, t: Timestamp) {
    let row_scan = crate::table::read_all(&h.f.lsm, t, WORK_BOUND).unwrap();
    assert_eq!(
        row_scan,
        crate::table::read_all(&h.r, t, WORK_BOUND).unwrap(),
        "the LSM's row scan at {t}"
    );
    for columns in [
        vec![ColumnId::ZERO, ColumnId::new(1)],
        vec![ColumnId::new(1)],
        vec![],
    ] {
        for filter in filters() {
            let want = want(&h.r, t, &columns, filter.as_ref());
            for max in [1, 2, 3, 7, 1_000] {
                let what = format!("{columns:?} {filter:?} max {max} at {t}");
                let (rows, shapes) = scan(&h.f, t, &columns, filter.as_ref(), max, false);
                assert_eq!(rows, want, "{what}");
                assert_contract(&rows, &shapes, &what);
                let (oracle, _) = scan(&h.f, t, &columns, filter.as_ref(), max, true);
                assert_eq!(oracle, want, "merge_all {what}");
            }
        }
    }
}

/// A random history: inserts, updates, deletes, delete-and-reinsert, hot rows (many versions
/// under a pinned snapshot, so they continue across groups), freezes, flushes, level-0
/// compactions and GC prunes; the scans compared at three snapshots after every step.
fn run_history(seed: u64, steps: usize) {
    let mut rng = ChaCha8Rng::seed_from_u64(seed);
    let target = [4, 8, 16][rng.random_range(0..3)];
    let mut h = H::new(target, target.max(8));
    let mut live: BTreeMap<i64, u64> = BTreeMap::new();
    let mut next_key = 0;
    for _ in 0..steps {
        match rng.random_range(0..100) {
            0..45 => {
                let mut muts = Vec::new();
                let mut touched = std::collections::BTreeSet::new();
                for _ in 0..rng.random_range(1..=6) {
                    let roll = rng.random_range(0..10);
                    if roll < 5 || live.is_empty() {
                        let k = next_key;
                        next_key += 1;
                        let s = h.sequence();
                        live.insert(k, s);
                        touched.insert(s);
                        muts.push(put(s, row(k, rng.random())));
                        continue;
                    }
                    let k = *live.keys().nth(rng.random_range(0..live.len())).unwrap();
                    let s = live[&k];
                    if !touched.insert(s) {
                        continue;
                    }
                    if roll < 8 {
                        muts.push(put(s, row(k, rng.random())));
                    } else {
                        live.remove(&k);
                        muts.push(delete(s));
                    }
                }
                h.commit(muts);
            }
            45..55 => {
                // A hot row: versions in consecutive commits (continued at the bound when
                // nothing prunes them).
                // Any live row (review of A6a, 4: not always the smallest key).
                let pick = (!live.is_empty()).then(|| rng.random_range(0..live.len()));
                if let Some((&k, &s)) = pick.and_then(|n| live.iter().nth(n)) {
                    for _ in 0..rng.random_range(5..30) {
                        h.commit(vec![put(s, row(k, rng.random()))]);
                    }
                }
            }
            55..70 => {
                h.f.lsm.freeze();
            }
            70..82 => {
                h.f.lsm.flush_oldest(&h.f.manifest).unwrap();
            }
            82..92 => {
                let _ = h.f.lsm.compact_level0(Tree::Rows, &h.f.manifest).unwrap();
            }
            _ => {
                let lower = crate::table::coverage_of(&h.f.lsm).lower.get();
                let horizon = ts(rng.random_range(lower..=h.now));
                while h.f.lsm.prune(horizon, 3).more {}
                while h.r.prune(horizon, 3).more {}
            }
        }
        let lower = h.f.lsm.lower().get();
        for t in [lower, rng.random_range(lower..=h.now), h.now] {
            assert_scans_equal(&h, ts(t));
        }
    }
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 16,
        ..nexdb_model::seed::proptest_config()
    })]

    /// Exit 2: the scan equals the Phase 15 merge and a row scan at every snapshot checked,
    /// with the amended chunk contract, over random histories.
    #[test]
    fn scan_equals_merge_all(seed in any::<u64>()) {
        run_history(seed, 40);
    }
}

/// A capture of one scan's counters at `t`.
fn counters(
    h: &H,
    t: Timestamp,
    columns: &[ColumnId],
    filter: Option<&ValueRange>,
    max: usize,
) -> (Vec<(RowId, Vec<Value>)>, crate::ScanStats) {
    let ((rows, _), stats) =
        crate::capture_scan_stats(|| scan(&h.f, t, columns, filter, max, false));
    assert_eq!(
        rows,
        want(&h.r, t, columns, filter),
        "the row oracle at {t}"
    );
    assert_eq!(
        stats.rows_examined,
        stats.rows_bulk + stats.rows_local + stats.rows_merged + stats.rows_skipped,
        "counters_sum_to_rows_examined"
    );
    (rows, stats)
}

const KV: [ColumnId; 2] = [ColumnId::ZERO, ColumnId::new(1)];

/// Exit 2: a fully compacted, insert-only table scans without the merge: every group is bulk.
#[test]
fn compacted_table_scans_without_merge() {
    let mut h = H::new(16, 16);
    h.insert(0..100);
    h.compact();
    let (_, s) = counters(&h, ts(h.now), &KV, None, 1_000);
    assert_eq!((s.rows_merged, s.rows_local), (0, 0));
    assert_eq!(s.groups_bulk, s.groups_total);
    assert_eq!((s.rows_bulk, s.rows_emitted), (100, 100));
    assert_eq!(s.values_boxed, 0);
}

/// Exit 2: a memtable entry inside a deep group merges that one row; the group's rows below
/// and above it are bulk, the group counted once (two slices).
#[test]
fn memtable_entry_inside_a_deep_group_merges_one_row() {
    let mut h = H::new(64, 64);
    let seqs = h.insert(0..40);
    h.compact();
    h.commit(vec![put(seqs[20], row(20, 7))]);
    let (_, s) = counters(&h, ts(h.now), &KV, None, 1_000);
    assert_eq!(s.rows_merged, 1);
    assert_eq!((s.rows_bulk, s.groups_bulk, s.groups_total), (39, 1, 1));
    assert_eq!(s.rows_emitted, 40);
    // R2-M6: the run's cells are gathered typed, never boxed (fails on the Phase 15 merge).
    assert_eq!(
        s.values_boxed, 0,
        "typed_merge_builds_no_value_per_run_cell"
    );
    assert_eq!(s.mem_values, 2, "the winner is the memtable's");
}

/// A filter on `k` that excludes every key below `from`.
fn keys_from(from: i64) -> ValueRange {
    ValueRange {
        column: ColumnId::ZERO,
        lower: Bound::Included(Value::Int64(from)),
        upper: Bound::Unbounded,
    }
}

/// Exit 2: an isolated group whose zone excludes the filter is skipped as one unit and reads no
/// chunk (fails on the Phase 15 merge, which reads every block).
#[test]
fn zone_excluded_isolated_group_reads_no_chunk() {
    let mut h = H::new(16, 16);
    h.insert(0..32); // two dense groups: k 0..16 and 16..32
    h.compact();
    let filter = keys_from(16);
    let (rows, s) = counters(&h, ts(h.now), &KV, Some(&filter), 1_000);
    assert_eq!(rows.len(), 16);
    assert_eq!((s.groups_skipped, s.rows_skipped), (1, 16));
    // The other group: dense, so its slots only (k, v): no sequences chunk.
    assert_eq!(s.chunks_read, 2, "the skipped group reads no chunk");
    assert_eq!((s.groups_loaded, s.rows_bulk), (1, 16));
    // skipped_group_is_one_unit: at max 1 the skip is a chunk of its own, examined through the
    // group's last sequence.
    let (rows, shapes) = scan(&h.f, ts(h.now), &KV, Some(&filter), 1, false);
    assert_eq!(rows.len(), 16);
    assert_eq!(
        shapes[0],
        (0, Some(row_id(15)), true),
        "skipped_group_is_one_unit"
    );
    assert_eq!(shapes.len(), 1 + 16 + 1);
}

/// Exit 2: the same group overlapped by an older source (a level-0 run below it) is not skipped
/// but merged.
#[test]
fn zone_excluded_group_with_an_older_overlap_is_merged() {
    let mut h = H::new(16, 16);
    let seqs = h.insert(0..16);
    h.flush(); // the older run
    // A newer run updating every row with keys the filter excludes.
    h.commit(
        seqs.iter()
            .map(|s| put(*s, row(i64::try_from(*s).unwrap(), 3)))
            .collect(),
    );
    h.flush();
    assert_eq!(h.f.lsm.status().row_runs[0], 2);
    let filter = keys_from(1_000);
    let (rows, s) = counters(&h, ts(h.now), &KV, Some(&filter), 1_000);
    assert!(rows.is_empty());
    assert_eq!(s.groups_skipped, 0);
    assert_eq!(s.rows_merged, 16);
}

/// Exit 2: a group holding versions above the snapshot is resolved locally, not merged.
#[test]
fn versions_above_the_snapshot_resolve_locally() {
    let mut h = H::new(64, 64);
    let seqs = h.insert(0..20);
    let t = ts(h.now);
    h.commit(vec![put(seqs[3], row(3, 9)), put(seqs[9], row(9, 9))]);
    h.compact();
    let (rows, s) = counters(&h, t, &KV, None, 1_000);
    assert_eq!(rows.len(), 20);
    assert_eq!((s.groups_local, s.rows_local, s.rows_merged), (1, 20, 0));
    // The newest snapshot sees the new versions, locally too.
    let (_, s) = counters(&h, ts(h.now), &KV, None, 1_000);
    assert_eq!((s.groups_local, s.rows_merged), (1, 0));
}

/// Exit 2: tombstones in an isolated group hide their rows (locally resolved).
#[test]
fn tombstones_in_an_isolated_group_hide_rows() {
    let mut h = H::new(64, 64);
    let seqs = h.insert(0..20);
    let pin = ts(h.now);
    h.commit(vec![delete(seqs[0]), delete(seqs[7]), delete(seqs[19])]);
    h.flush();
    // One run of the inserts and the tombstones (the pinned snapshot keeps both).
    while h.f.lsm.compact_level0(Tree::Rows, &h.f.manifest).unwrap() {}
    let (rows, s) = counters(&h, ts(h.now), &KV, None, 1_000);
    assert_eq!(rows.len(), 17);
    assert_eq!((s.groups_local, s.rows_merged), (1, 0));
    let (rows, _) = counters(&h, pin, &KV, None, 1_000);
    assert_eq!(rows.len(), 20);
}

/// R2-M3: a continued sequence (a hot row's 40 versions at `max_group_entries` 8) is merged
/// across its groups at every snapshot, while the rows around it are sliced.
#[test]
fn continued_sequence_is_merged_across_groups() {
    let mut h = H::new(8, 8);
    let seqs = h.insert(0..10);
    let mut stamps = vec![ts(h.now)];
    for v in 0..40 {
        stamps.push(h.commit(vec![put(seqs[5], row(5, v))]));
    }
    h.insert(10..20);
    stamps.push(ts(h.now));
    h.flush();
    let runs = h.f.lsm.load().version.rows().level(0).to_vec();
    assert!(
        runs.iter()
            .flat_map(|r| r.groups().to_vec())
            .filter(|m| m.continued)
            .count()
            >= 4,
        "the hot row continues"
    );
    for t in stamps {
        let (_, s) = counters(&h, t, &KV, None, 1_000);
        assert_eq!(s.rows_merged, 1, "the continued sequence at {t}");
        assert_eq!(s.rows_examined, 20);
        assert_scans_equal(&h, t);
    }
}

/// R2-M1: one source whose group ends with a continued sequence, scanned at `max = 1`: that
/// sequence is resolved by the merge across both groups, its winner in the first group while
/// the source leaves it (captured), or a tombstone or an excluded put there.
#[test]
fn continued_last_sequence_at_max_1_over_one_source() {
    let mut h = H::new(4, 4);
    let seqs = h.insert(0..3);
    for v in 0..10 {
        h.commit(vec![put(seqs[2], row(2, v))]);
    }
    h.commit(vec![delete(seqs[1])]);
    h.insert(3..6);
    h.flush();
    assert_eq!(h.f.lsm.status().row_runs[0], 1, "one source");
    for t in 1..=h.now {
        for max in [1, 2] {
            let (rows, shapes) = scan(&h.f, ts(t), &KV, None, max, false);
            assert_eq!(rows, want(&h.r, ts(t), &KV, None), "at {t} max {max}");
            assert_contract(&rows, &shapes, "max 1");
        }
        // A filter excluding the newest version's group hides the row (the winner stays the
        // excluded put, never an older version of the next group).
        let filter = ValueRange {
            column: ColumnId::new(1),
            lower: Bound::Included(Value::text("xxxxxxxxx")),
            upper: Bound::Unbounded,
        };
        let (rows, _) = scan(&h.f, ts(t), &KV, Some(&filter), 1, false);
        assert_eq!(
            rows,
            want(&h.r, ts(t), &KV, Some(&filter)),
            "filtered at {t}"
        );
    }
}

/// R3-H2: a dense group reads no sequences chunk; a clean group with gaps reads its sequences.
#[test]
fn dense_group_reads_no_sequences_chunk() {
    let mut h = H::new(32, 32);
    h.insert(0..32);
    h.compact();
    let (_, s) = counters(&h, ts(h.now), &[ColumnId::ZERO], None, 1_000);
    assert_eq!((s.groups_loaded, s.chunks_read), (1, 1), "the slot alone");
}

/// R3-H2: see [`dense_group_reads_no_sequences_chunk`].
#[test]
fn non_dense_clean_group_reads_its_sequences() {
    let mut h = H::new(32, 32);
    let seqs = h.insert(0..32);
    h.commit(seqs.iter().step_by(4).map(|s| delete(*s)).collect());
    // The horizon at the newest commit: the compaction drops the tombstones at the base level,
    // leaving gaps.
    while h.f.lsm.prune(ts(h.now), 3).more {}
    while h.r.prune(ts(h.now), 3).more {}
    h.compact();
    let groups = h.f.lsm.load().version.rows().level(1)[0].groups().to_vec();
    assert!(groups[0].clean && !groups[0].dense());
    let (rows, s) = counters(&h, ts(h.now), &[ColumnId::ZERO], None, 1_000);
    assert_eq!(rows.len(), 24);
    assert_eq!(
        (s.groups_loaded, s.chunks_read),
        (1, 2),
        "sequences and the slot"
    );
}

/// Finding L1 and R2-L6: a loaded group's slice the zone excludes emits nothing, reads no
/// filter chunk, and counts its sequences (not its positions) in `rows_skipped`.
#[test]
fn excluded_slice_reads_no_filter_chunk_and_counts_sequences() {
    let mut h = H::new(64, 64);
    let seqs = h.insert(0..20);
    // Versions (several positions per sequence) for every row, then a memtable entry in the
    // middle so the group is loaded and sliced around it.
    h.commit(
        seqs.iter()
            .map(|s| put(*s, row(i64::try_from(*s).unwrap(), 1)))
            .collect(),
    );
    h.compact();
    h.commit(vec![put(seqs[10], row(10, 2))]);
    let filter = keys_from(1_000);
    let (rows, s) = counters(&h, ts(h.now), &KV, Some(&filter), 1_000);
    assert!(rows.is_empty());
    assert_eq!(s.groups_skipped, 0, "loaded: not isolated");
    assert_eq!(
        s.rows_skipped, 19,
        "two slices, their sequences (not their 38 positions)"
    );
    assert_eq!(s.rows_merged, 1);
    // The sequences chunk (the slices' bounds) and the merged sequence's timestamps and kinds;
    // never the filter's slot.
    assert_eq!(s.chunks_read, 3);
}

/// Exit 2: a row-primary LSM table (entries runs) merges every entry.
#[test]
fn row_primary_lsm_table_merges_every_entry() {
    let f = Fixture::new(roomy());
    let r = RefAuthority::new(def(), ts(0), 0, f.locks.clone()).with_batch(3);
    f.checkpoint(0);
    let mut h = H { f, r, now: 0 };
    h.insert(0..30);
    h.compact();
    let (_, s) = counters(&h, ts(h.now), &KV, None, 1_000);
    assert_eq!((s.rows_merged, s.rows_examined, s.rows_bulk), (30, 30, 0));
    assert_eq!(s.groups_total, 0);
}

/// Finding M8: the debug checks (a skipped group's values, a dense group's sequences) read
/// without counters: the counts above hold in debug builds, and are those of release builds.
#[test]
fn debug_checks_move_no_counter() {
    let mut h = H::new(16, 16);
    h.insert(0..32);
    h.compact();
    let filter = keys_from(16);
    let (_, s) = counters(&h, ts(h.now), &KV, Some(&filter), 1_000);
    assert_eq!(s.chunks_read, 2);
    assert_eq!(
        h.f.env.cache.stats().chunks_read,
        0,
        "the point counter neither"
    );
}

// ---------------------------------------------------------------------------------------------
// Review of A6a (2): deterministic cases for rules the property test alone caught

/// `v` with `row(k, v)`'s text `"x" × 8` (passes [`long_text`]).
const LONG: u64 = 8;
/// `v` with `row(k, v)`'s text `"x"` (fails [`long_text`]).
const SHORT: u64 = 1;

/// Text at least `"xxxx"`.
fn long_text() -> ValueRange {
    ValueRange {
        column: ColumnId::new(1),
        lower: Bound::Included(Value::text("xxxx")),
        upper: Bound::Unbounded,
    }
}

/// M13: a zone-excluded *continued* group (of two sequences) is not skipped: its last row's
/// newest version (failing the filter) hides the older versions in the next group, which pass
/// it.
#[test]
fn a_zone_excluded_continued_group_is_not_skipped() {
    let mut h = H::new(4, 4);
    // Group 0: row a (short) and the hot row's three newest (short) versions, continued;
    // group 1: the hot row's older versions (long) and rows 1 and 2.
    let a = h.sequence();
    h.commit(vec![put(a, row(9, SHORT))]);
    let s = h.sequence();
    for _ in 0..4 {
        h.commit(vec![put(s, row(0, LONG))]);
    }
    for _ in 0..3 {
        h.commit(vec![put(s, row(0, SHORT))]);
    }
    h.insert(1..3);
    h.flush();
    let groups = h.f.lsm.load().version.rows().level(0)[0].groups().to_vec();
    assert!(
        groups[0].continued && groups[0].first_seq == a && groups[0].last_seq == s,
        "{groups:?}"
    );
    let filter = long_text();
    let (rows, _) = counters(&h, ts(h.now), &KV, Some(&filter), 1_000);
    assert!(rows.is_empty(), "the newest version fails the filter");
    // At a snapshot before the short versions the long one is visible.
    let (rows, _) = counters(&h, ts(5), &KV, Some(&filter), 1_000);
    assert_eq!(rows.len(), 1);
}

/// M14: a group whose `last_seq` equals another source's head is not isolated: its last
/// sequence is merged, and the newer version (failing the filter) hides the older source's.
#[test]
fn a_group_ending_at_another_head_is_merged_there() {
    let mut h = H::new(16, 16);
    // Sequences 0..15 allocated first; 15..31 inserted into the older source (level 1).
    let early: Vec<u64> = (0..15).map(|_| h.sequence()).collect();
    let late = h.insert(15..31);
    h.commit(
        late.iter()
            .zip(15..)
            .map(|(s, k)| put(*s, row(k, LONG)))
            .collect(),
    );
    h.compact();
    // The newer source (level 0): 0..15 and 15, all failing the filter.
    let mut muts: Vec<RowMutation> = early
        .iter()
        .zip(100..)
        .map(|(s, k)| put(*s, row(k, SHORT)))
        .collect();
    muts.push(put(late[0], row(15, SHORT)));
    h.commit(muts);
    h.flush();
    let status = h.f.lsm.status();
    assert_eq!((status.row_runs[0], status.row_runs[1]), (1, 1));
    let l0 = h.f.lsm.load().version.rows().level(0)[0].groups().to_vec();
    assert_eq!((l0[0].first_seq, l0[0].last_seq), (0, late[0]));
    let filter = long_text();
    let (rows, s) = counters(&h, ts(h.now), &KV, Some(&filter), 1_000);
    assert_eq!(
        rows.len(),
        15,
        "16..31 pass; 15's newer version hides the older one"
    );
    assert!(rows.iter().all(|(id, _)| id.sequence > late[0]));
    assert_eq!((s.groups_skipped, s.rows_merged), (0, 1));
}

/// M1: a group whose single sequence is its first and its last, and is continued, sends that
/// sequence to the merge at the group's boundary.
#[test]
fn a_continued_single_sequence_group_is_merged_at_its_boundary() {
    let mut h = H::new(4, 4);
    let s = h.sequence();
    for v in 0..6 {
        h.commit(vec![put(s, row(0, v))]);
    }
    h.insert(1..3);
    h.flush();
    let g = h.f.lsm.load().version.rows().level(0)[0].groups().to_vec();
    assert!(g[0].continued && g[0].first_seq == g[0].last_seq, "{g:?}");
    for t in 1..=h.now {
        let (rows, s1) = counters(&h, ts(t), &KV, None, 1_000);
        assert_eq!(rows.len(), want(&h.r, ts(t), &KV, None).len());
        assert_eq!(s1.rows_merged, 1, "at {t}");
    }
}

/// M6 and M7: merge winners of one group wait for one gather; two of them land in their own
/// rows (the source row of each), and they are gathered before the group's continued last
/// sequence moves the source on.
#[test]
fn group_winners_are_gathered_into_their_rows_before_a_continuation() {
    let mut h = H::new(8, 8);
    let seqs = h.insert(0..6);
    h.compact(); // level 1: every row, older
    // Level 0: rows 1 and 3 updated (merged against level 1), then a hot row 5 continued.
    h.commit(vec![put(seqs[1], row(1, 3)), put(seqs[3], row(3, 4))]);
    for v in 0..12 {
        h.commit(vec![put(seqs[5], row(5, v))]);
    }
    h.flush();
    let g = h.f.lsm.load().version.rows().level(0)[0].groups().to_vec();
    assert!(g[0].continued, "{g:?}");
    let (rows, s) = counters(&h, ts(h.now), &KV, None, 1_000);
    // (The rows equal the oracle's: `counters` checks it.)
    assert_eq!(rows[1].1[1], Value::text("xxx"));
    assert_eq!(rows[3].1[1], Value::text("xxxx"));
    assert_eq!(rows[5].1[1], Value::text("xx"));
    assert_eq!(s.rows_merged, 3, "rows 1, 3 and 5 are in both sources");
}

/// M17: a local slice's candidates are not contiguous puts (an older version between them):
/// the filter is gathered at the candidates, not selected over the put range.
#[test]
fn a_local_slice_filters_its_candidates_only() {
    let mut h = H::new(64, 64);
    let seqs = h.insert(0..8);
    // Every row's older version passes the filter, its newer version fails it.
    h.commit(
        seqs.iter()
            .zip(0..)
            .map(|(s, k)| put(*s, row(k, LONG)))
            .collect(),
    );
    h.commit(
        seqs.iter()
            .zip(0..)
            .map(|(s, k)| put(*s, row(k, SHORT)))
            .collect(),
    );
    h.compact();
    let filter = long_text();
    let (rows, s) = counters(&h, ts(h.now), &KV, Some(&filter), 1_000);
    assert!(rows.is_empty());
    assert_eq!((s.rows_local, s.rows_merged), (8, 0));
    let (rows, _) = counters(&h, ts(h.now - 1), &KV, Some(&filter), 1_000);
    assert_eq!(rows.len(), 8);
}
