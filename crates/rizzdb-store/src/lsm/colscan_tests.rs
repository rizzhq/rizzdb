//! Table-columns scan tests over run format 2.
//! Every test compares the scan with two oracles at its snapshots: the merge-all oracle
//! (`merge_all`) and a row scan (the reference authority fed the same history, and the LSM's own
//! `LsmRowScan`). The counter tests pin each path (skip, excluded slice, bulk, local, merge) on
//! constructed roots, so that a path that misroutes a sequence changes a count.

use std::ops::Bound;

use rizzdb_core::ValueRange;

use super::*;
use crate::table::{Projection, RowIdRange};
use rizzdb_lsm::colscan::ColumnChunks;
use rizzdb_lsm::group::ChunkId;

/// A column-primary fixture with groups closing at `target` entries and continuing at `max`,
/// memtables that never freeze on their own.
fn fixture(target: usize, max: usize) -> (Fixture, RefAuthority) {
    fixture_with(LsmConfig {
        group_entries: [target, target],
        group_bytes: [1 << 20, 1 << 20],
        max_group_entries: max,
        ..roomy()
    })
}

fn fixture_with(config: LsmConfig) -> (Fixture, RefAuthority) {
    // The scan's own read and checks: no scan leaves its chunks in the cache (a scan that
    // does: `fixture_keeping`).
    fixture_keeping(LsmConfig {
        scan_chunks: false,
        ..config
    })
}

/// [`fixture_with`] as `config` says: a scan of columns small against the block cache leaves
/// its chunks there.
fn fixture_keeping(config: LsmConfig) -> (Fixture, RefAuthority) {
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
        Self::over(fixture(target, max))
    }

    /// Item A7: groups closing at `target` entries, and runs that never split (one run a
    /// level), so a compacted table is one group of one run.
    fn single_run(target: usize) -> Self {
        Self::over(fixture_with(LsmConfig {
            group_entries: [target, target],
            group_bytes: [1 << 20, 1 << 20],
            max_group_entries: target,
            run_target_bytes: 1 << 30,
            ..roomy()
        }))
    }

    fn over((f, r): (Fixture, RefAuthority)) -> Self {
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

/// The scan's rows and chunk shapes at `t` (`oracle`: the merge-all scan, opened by
/// [`merge_all_oracle`] on sources of its own).
fn scan(
    f: &Fixture,
    t: Timestamp,
    columns: &[ColumnId],
    filter: &[ValueRange],
    max: usize,
    oracle: bool,
) -> (Vec<(RowId, Vec<Value>)>, Vec<Shape>) {
    type Next<'a> = Box<dyn FnMut(usize) -> (rizzdb_core::Batch, Option<RowId>, bool) + 'a>;
    let mut next: Next<'_> = if oracle {
        let mut s = merge_all_oracle(f, t, columns, filter);
        Box::new(move |max| {
            let chunk = s.next_chunk(max).unwrap();
            (chunk.batch, chunk.examined_through, chunk.more)
        })
    } else {
        let projection = Projection::Columns {
            def: &f.def,
            columns,
        };
        let mut s = f
            .lsm
            .scan(
                t,
                ScanRequest {
                    range: RowIdRange::all(),
                    projection,
                    filter,
                    text_filters: &[],
                    json_filters: &[],
                    json_projs: &[],
                    resources: None,
                },
            )
            .unwrap();
        Box::new(move |max| {
            let chunk = s.next_chunk(max).unwrap();
            let batch = chunk.fetched.into_batch().unwrap();
            (batch, chunk.examined_through, chunk.more)
        })
    };
    let mut rows = Vec::new();
    let mut shapes = Vec::new();
    loop {
        let (batch, examined_through, more) = next(max);
        let r = batch.rows();
        assert!(r.len() <= max, "a chunk returns at most max rows");
        shapes.push((r.len(), examined_through, more));
        rows.extend(r);
        if !more {
            return (rows, shapes);
        }
    }
}

/// The merge-all oracle at `t` on the table's published root, its input built here from the
/// root itself rather than by `LsmRoot::column_scan_input`, which the scan under test uses
/// (code review of 29b batch 2, finding 12: with a shared input a wrong or missing source
/// would be the same on both sides): the active memtable, then the frozen ones ordered newest
/// first by their freeze timestamps, and the version.
fn merge_all_oracle(
    f: &Fixture,
    t: Timestamp,
    columns: &[ColumnId],
    filter: &[ValueRange],
) -> rizzdb_lsm::colscan::MergeAllScan {
    let positions = crate::chunked::column_positions(&f.def, columns, filter).unwrap();
    let input = rizzdb_lsm::colscan::ColumnScanInput::new(f.lsm.load(), |root| {
        let mut frozen: Vec<&Frozen> = root.frozen.iter().map(|m| &**m).collect();
        frozen.sort_by_key(|m| std::cmp::Reverse(m.freeze_ts));
        let mems = std::iter::once(root.mem.rows.clone())
            .chain(frozen.into_iter().map(|m| m.mem.rows.clone()))
            .collect();
        (mems, root.version.clone())
    });
    rizzdb_lsm::colscan::LsmColumnScan::merge_all(
        input,
        t,
        &f.lsm.schema().format,
        &f.def,
        &positions,
        filter
            .iter()
            .map(|r| (r.column.index(), r.clone()))
            .collect(),
        Box::new(|_| {}),
    )
    .unwrap()
}

/// The row oracle: the reference's rows at `t`, projected and filtered.
fn want(
    r: &RefAuthority,
    t: Timestamp,
    columns: &[ColumnId],
    filter: &[ValueRange],
) -> Vec<(RowId, Vec<Value>)> {
    crate::table::read_all(r, t, WORK_BOUND)
        .unwrap()
        .into_iter()
        .filter(|(_, row)| {
            filter
                .iter()
                .all(|f| f.matches(&row.values()[f.column.index()]))
        })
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

/// The filters the checks run: none, a key range, an empty key range, a text range, and
/// conjunctions: the key and the text ranges in both orders, a text range no row passes after a
/// key range, and three ranges with two on the text column.
fn filters() -> Vec<Vec<ValueRange>> {
    let keys = ValueRange {
        column: ColumnId::ZERO,
        lower: Bound::Included(Value::Int64(5)),
        upper: Bound::Excluded(Value::Int64(40)),
    };
    let no_keys = ValueRange {
        column: ColumnId::ZERO,
        lower: Bound::Included(Value::Int64(1_000_000)),
        upper: Bound::Unbounded,
    };
    let text = ValueRange {
        column: ColumnId::new(1),
        lower: Bound::Included(Value::text("xxxx")),
        upper: Bound::Unbounded,
    };
    let short = ValueRange {
        column: ColumnId::new(1),
        lower: Bound::Unbounded,
        upper: Bound::Excluded(Value::text("xxxxxx")),
    };
    let no_text = ValueRange {
        column: ColumnId::new(1),
        lower: Bound::Excluded(Value::text("y")),
        upper: Bound::Unbounded,
    };
    vec![
        vec![],
        vec![keys.clone()],
        vec![no_keys.clone()],
        vec![text.clone()],
        vec![keys.clone(), text.clone()],
        vec![text.clone(), keys.clone()],
        vec![keys.clone(), no_text],
        vec![text.clone(), no_keys],
        vec![text, keys, short],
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
            let want = want(&h.r, t, &columns, &filter);
            for max in [1, 2, 3, 7, 1_000] {
                let what = format!("{columns:?} {filter:?} max {max} at {t}");
                let (rows, shapes) = scan(&h.f, t, &columns, &filter, max, false);
                let (oracle, _) = scan(&h.f, t, &columns, &filter, max, true);
                assert_eq!(rows, oracle, "the scan against merge_all, {what}");
                assert_eq!(oracle, want, "merge_all {what}");
                assert_contract(&rows, &shapes, &what);
            }
        }
    }
}

/// A random history: inserts, updates, deletes, delete-and-reinsert, hot rows (many versions
/// under a pinned snapshot, so they continue across groups), freezes, flushes, level-0
/// compactions and GC prunes; the scans compared at three snapshots after every step.
fn run_history(seed: u64, steps: usize) {
    run_history_with(seed, steps, &mut |h, t, _| assert_scans_equal(h, t));
}

/// [`run_history`] with `check` at the three snapshots of every step (item A10c: the fetch).
fn run_history_with(
    seed: u64,
    steps: usize,
    check: &mut dyn FnMut(&H, Timestamp, &mut ChaCha8Rng),
) {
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
            check(&h, ts(t), &mut rng);
        }
    }
}

/// No published root offers one sequence at one timestamp from two
/// sources, so the scan's choice on a tie is free; a debug assertion pins it. An input built
/// by hand that offers the active memtable twice trips it.
#[cfg(debug_assertions)]
#[test]
#[should_panic(expected = "two scan sources offer")]
fn two_sources_offering_one_entry_are_an_engine_bug() {
    let mut h = H::new(4, 8);
    h.insert(0..3);
    let input = rizzdb_lsm::colscan::ColumnScanInput::new(h.f.lsm.load(), |root| {
        let twice = vec![root.mem.rows.clone(), root.mem.rows.clone()];
        (twice, root.version.clone())
    });
    let positions = crate::chunked::column_positions(&h.f.def, &[ColumnId::ZERO], &[]).unwrap();
    let mut s = rizzdb_lsm::colscan::LsmColumnScan::new(
        input,
        ts(h.now),
        &h.f.lsm.schema().format,
        &h.f.def,
        &positions,
        Vec::new(),
        Box::new(|_| {}),
    )
    .unwrap();
    let mut rows = 0;
    loop {
        let chunk = s.next_chunk(8).unwrap();
        rows += chunk.batch.rows().len();
        if !chunk.more {
            break;
        }
    }
    panic!("the scan chose a source on a tie and returned {rows} rows");
}

/// The same invariant on the format-2 path
/// (`consume_group`): an input built by hand that offers a flushed run beside the run its
/// compaction wrote (the same entries; a compaction's inputs and outputs never share a
/// published version) trips the assertion.
#[cfg(debug_assertions)]
#[test]
#[should_panic(expected = "two scan sources offer")]
fn two_runs_offering_one_entry_are_an_engine_bug() {
    let mut h = H::new(4, 8);
    let seqs = h.insert(0..3);
    h.flush();
    let flushed = h.f.lsm.load().version.rows().level(0)[0].clone();
    // A second level-0 run inside the first one's sequences (the compaction merges, not
    // moves); rows 0 and 2 keep their one entry, offered by both runs.
    h.commit(vec![put(seqs[1], row(1, 7))]);
    h.flush();
    h.compact();
    let input = rizzdb_lsm::colscan::ColumnScanInput::new(h.f.lsm.load(), |root| {
        let rows = root.version.rows();
        assert!(rows.level(0).is_empty(), "compacted");
        let compacted = rows.level(1)[0].clone();
        assert_ne!(compacted.id(), flushed.id());
        let both = rizzdb_lsm::Levels::new(
            rows.tree(),
            rows.table(),
            vec![vec![flushed], vec![compacted]],
        )
        .unwrap();
        let version = root.version.with_tree(both);
        (Vec::new(), Arc::new(version))
    });
    let positions = crate::chunked::column_positions(&h.f.def, &[ColumnId::ZERO], &[]).unwrap();
    let mut s = rizzdb_lsm::colscan::LsmColumnScan::new(
        input,
        ts(h.now),
        &h.f.lsm.schema().format,
        &h.f.def,
        &positions,
        Vec::new(),
        Box::new(|_| {}),
    )
    .unwrap();
    let mut rows = 0;
    loop {
        let chunk = s.next_chunk(8).unwrap();
        rows += chunk.batch.rows().len();
        if !chunk.more {
            break;
        }
    }
    panic!("the scan chose a run on a tie and returned {rows} rows");
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 16,
        ..rizzdb_seed::proptest_config()
    })]

    /// The scan equals the merge-all oracle and a row scan at every snapshot checked,
    /// with the amended chunk contract, over random histories.
    #[test]
    fn slow_scan_equals_merge_all(seed in any::<u64>()) {
        run_history(seed, 40);
    }

    /// Item A10c: the batched column fetch (`multi_get` with `Projection::Columns`) equals the
    /// per-key path and the reference at every snapshot checked, over the same random
    /// histories (memtables, level 0, tombstones, hot rows' versions and unclean groups,
    /// pruned snapshots), for id sets with present, deleted and never-allocated ids.
    #[test]
    fn slow_column_fetch_equals_the_per_key_path(seed in any::<u64>()) {
        run_history_with(seed, 40, &mut assert_fetch_equal);
    }
}

/// Item A10c: `multi_get`'s batch at `t` equals the per-key path's and the reference's, for
/// every column set and three id sets (every sequence up to two past the last allocated, a
/// random half, every third).
fn assert_fetch_equal(h: &H, t: Timestamp, rng: &mut ChaCha8Rng) {
    let last = h.r.allocate_sequence();
    assert_eq!(
        h.f.lsm.allocate_sequence(),
        last,
        "both authorities allocate alike"
    );
    let all: Vec<RowId> = (0..last + 2).map(row_id).collect();
    let half: Vec<RowId> = all
        .iter()
        .copied()
        .filter(|_| rng.random_bool(0.5))
        .collect();
    let third: Vec<RowId> = all.iter().copied().step_by(3).collect();
    for ids in [&all, &half, &third] {
        for columns in [
            vec![ColumnId::ZERO, ColumnId::new(1)],
            vec![ColumnId::new(1), ColumnId::ZERO],
            vec![ColumnId::new(1)],
            vec![],
        ] {
            let projection = Projection::Columns {
                def: &h.f.def,
                columns: &columns,
            };
            let got =
                h.f.lsm
                    .multi_get(t, ids, projection, ReadCache::Fill, None)
                    .unwrap()
                    .into_batch()
                    .unwrap();
            let per_key =
                h.f.lsm
                    .multi_get_per_key(t, ids, projection)
                    .unwrap()
                    .into_batch()
                    .unwrap();
            let reference =
                h.r.multi_get(t, ids, projection, ReadCache::Fill, None)
                    .unwrap()
                    .into_batch()
                    .unwrap();
            let what = format!("{columns:?} at {t}, {} ids", ids.len());
            assert_eq!(got.rows(), per_key.rows(), "the per-key path: {what}");
            assert_eq!(got.rows(), reference.rows(), "the reference: {what}");
            assert_eq!(
                got.columns
                    .iter()
                    .map(rizzdb_core::Column::data_type)
                    .collect::<Vec<_>>(),
                columns
                    .iter()
                    .map(|c| h.f.def.columns[c.index()].data_type)
                    .collect::<Vec<_>>(),
                "typed columns: {what}"
            );
        }
    }
}

/// A capture of one scan's counters at `t`.
fn counters(
    h: &H,
    t: Timestamp,
    columns: &[ColumnId],
    filter: &[ValueRange],
    max: usize,
) -> (Vec<(RowId, Vec<Value>)>, rizzdb_lsm::scan_stats::ScanStats) {
    let ((rows, _), stats) =
        rizzdb_lsm::scan_stats::capture_scan_stats(|| scan(&h.f, t, columns, filter, max, false));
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
    let (_, s) = counters(&h, ts(h.now), &KV, &[], 1_000);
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
    let (_, s) = counters(&h, ts(h.now), &KV, &[], 1_000);
    assert_eq!(s.rows_merged, 1);
    assert_eq!((s.rows_bulk, s.groups_bulk, s.groups_total), (39, 1, 1));
    assert_eq!(s.rows_emitted, 40);
    // The run's cells are gathered typed, never boxed (fails on the merge-all oracle).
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
/// chunk (fails on the merge-all oracle, which reads every block).
#[test]
fn zone_excluded_isolated_group_reads_no_chunk() {
    let mut h = H::new(16, 16);
    h.insert(0..32); // two dense groups: k 0..16 and 16..32
    h.compact();
    let filter = keys_from(16);
    let (rows, s) = counters(&h, ts(h.now), &KV, std::slice::from_ref(&filter), 1_000);
    assert_eq!(rows.len(), 16);
    assert_eq!((s.groups_skipped, s.rows_skipped), (1, 16));
    // The other group: dense, so its slots only (k, v): no sequences chunk.
    assert_eq!(s.chunks_read, 2, "the skipped group reads no chunk");
    assert_eq!((s.groups_loaded, s.rows_bulk), (1, 16));
    // skipped_group_is_one_unit: at max 1 the skip is a chunk of its own, examined through the
    // group's last sequence.
    let (rows, shapes) = scan(
        &h.f,
        ts(h.now),
        &KV,
        std::slice::from_ref(&filter),
        1,
        false,
    );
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
    let (rows, s) = counters(&h, ts(h.now), &KV, std::slice::from_ref(&filter), 1_000);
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
    let (rows, s) = counters(&h, t, &KV, &[], 1_000);
    assert_eq!(rows.len(), 20);
    assert_eq!((s.groups_local, s.rows_local, s.rows_merged), (1, 20, 0));
    // The newest snapshot sees the new versions, locally too.
    let (_, s) = counters(&h, ts(h.now), &KV, &[], 1_000);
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
    let (rows, s) = counters(&h, ts(h.now), &KV, &[], 1_000);
    assert_eq!(rows.len(), 17);
    assert_eq!((s.groups_local, s.rows_merged), (1, 0));
    let (rows, _) = counters(&h, pin, &KV, &[], 1_000);
    assert_eq!(rows.len(), 20);
}

/// Puts after a tombstone form a local
/// slice whose candidates are their whole put range (`n = R`) at positions one above their put
/// indices, so a filter on the FOR slot `k` takes the select path (`select_i64`) there; the
/// scan equals both oracles, at the snapshot with the tombstone and at the one before it.
/// The tombstone is the first row's: a tombstone between puts whose old put the pinned
/// snapshot keeps leaves a gap among the candidates (`n < R`), which the select path does not
/// take. `select_slices` counts the slices that took it (batch A review, finding 5).
#[test]
fn a_slice_after_a_tombstone_takes_the_select_path() {
    let mut h = H::new(64, 64);
    let seqs = h.insert(0..20);
    let pin = ts(h.now);
    h.commit(vec![delete(seqs[0])]);
    h.flush();
    // One run of the inserts and the tombstone (the pinned snapshot keeps both).
    while h.f.lsm.compact_level0(Tree::Rows, &h.f.manifest).unwrap() {}
    for (from, live) in [(0, 19), (3, 17), (12, 8)] {
        let before = rizzdb_lsm::colscan::select_slices();
        let (rows, s) = counters(
            &h,
            ts(h.now),
            &KV,
            std::slice::from_ref(&keys_from(from)),
            1_000,
        );
        assert_eq!(rows.len(), live, "from {from}");
        assert_eq!((s.groups_local, s.rows_merged), (1, 0), "from {from}");
        assert_eq!(
            rizzdb_lsm::colscan::select_slices() - before,
            1,
            "from {from}: the slice takes the select path"
        );
    }
    assert_scans_equal(&h, ts(h.now));
    assert_scans_equal(&h, pin);
}

/// R2-M3: a continued sequence (a hot row's 40 versions at `max_group_entries` 8) is merged
/// across its groups at every snapshot, while the rows around it are sliced.
#[test]
fn slow_continued_sequence_is_merged_across_groups() {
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
            .flat_map(|r| r.groups().unwrap().to_vec())
            .filter(|m| m.continued)
            .count()
            >= 4,
        "the hot row continues"
    );
    for t in stamps {
        let (_, s) = counters(&h, t, &KV, &[], 1_000);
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
            let (rows, shapes) = scan(&h.f, ts(t), &KV, &[], max, false);
            assert_eq!(rows, want(&h.r, ts(t), &KV, &[]), "at {t} max {max}");
            assert_contract(&rows, &shapes, "max 1");
        }
        // A filter excluding the newest version's group hides the row (the winner stays the
        // excluded put, never an older version of the next group).
        let filter = ValueRange {
            column: ColumnId::new(1),
            lower: Bound::Included(Value::text("xxxxxxxxx")),
            upper: Bound::Unbounded,
        };
        let (rows, _) = scan(&h.f, ts(t), &KV, std::slice::from_ref(&filter), 1, false);
        assert_eq!(
            rows,
            want(&h.r, ts(t), &KV, std::slice::from_ref(&filter)),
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
    let (_, s) = counters(&h, ts(h.now), &[ColumnId::ZERO], &[], 1_000);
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
    let groups = h.f.lsm.load().version.rows().level(1)[0]
        .groups()
        .unwrap()
        .to_vec();
    assert!(groups[0].clean && !groups[0].dense());
    let (rows, s) = counters(&h, ts(h.now), &[ColumnId::ZERO], &[], 1_000);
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
    let (rows, s) = counters(&h, ts(h.now), &KV, std::slice::from_ref(&filter), 1_000);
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
    let (_, s) = counters(&h, ts(h.now), &KV, &[], 1_000);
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
    let (_, s) = counters(&h, ts(h.now), &KV, std::slice::from_ref(&filter), 1_000);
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
    let groups = h.f.lsm.load().version.rows().level(0)[0]
        .groups()
        .unwrap()
        .to_vec();
    assert!(
        groups[0].continued && groups[0].first_seq == a && groups[0].last_seq == s,
        "{groups:?}"
    );
    let filter = long_text();
    let (rows, _) = counters(&h, ts(h.now), &KV, std::slice::from_ref(&filter), 1_000);
    assert!(rows.is_empty(), "the newest version fails the filter");
    // At a snapshot before the short versions the long one is visible.
    let (rows, _) = counters(&h, ts(5), &KV, std::slice::from_ref(&filter), 1_000);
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
    let l0 = h.f.lsm.load().version.rows().level(0)[0]
        .groups()
        .unwrap()
        .to_vec();
    assert_eq!((l0[0].first_seq, l0[0].last_seq), (0, late[0]));
    let filter = long_text();
    let (rows, s) = counters(&h, ts(h.now), &KV, std::slice::from_ref(&filter), 1_000);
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
    let g = h.f.lsm.load().version.rows().level(0)[0]
        .groups()
        .unwrap()
        .to_vec();
    assert!(g[0].continued && g[0].first_seq == g[0].last_seq, "{g:?}");
    for t in 1..=h.now {
        let (rows, s1) = counters(&h, ts(t), &KV, &[], 1_000);
        assert_eq!(rows.len(), want(&h.r, ts(t), &KV, &[]).len());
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
    let g = h.f.lsm.load().version.rows().level(0)[0]
        .groups()
        .unwrap()
        .to_vec();
    assert!(g[0].continued, "{g:?}");
    let (rows, s) = counters(&h, ts(h.now), &KV, &[], 1_000);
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
    let (rows, s) = counters(&h, ts(h.now), &KV, std::slice::from_ref(&filter), 1_000);
    assert!(rows.is_empty());
    assert_eq!((s.rows_local, s.rows_merged), (8, 0));
    let (rows, _) = counters(&h, ts(h.now - 1), &KV, std::slice::from_ref(&filter), 1_000);
    assert_eq!(rows.len(), 8);
}

// ---------------------------------------------------------------------------------------------
// Item A6b: checks on the scan's chunks (the spec's "Checks on the scan's chunks"). Each mode
// has a test that fails without its check: structural (a flipped bit under the old CRC),
// fused (a violation under a valid CRC that only the folded slices see), and full at cache
// insert (the same violation through a point read).

/// The rows of the check tests: one compacted dense group of 3 000 entries (so a chunk spans
/// three `next_chunk` calls at the default `work_batch`).
const CHECKED_ROWS: i64 = 3_000;

fn checked_table() -> H {
    checked(H::new(4_096, 4_096))
}

/// [`checked_table`] whose scans leave their chunks in a block cache of `memory_budget / 2`
/// bytes when they are small against it.
fn kept_table(memory_budget: u64) -> H {
    checked(H::over(fixture_keeping(LsmConfig {
        group_entries: [4_096, 4_096],
        group_bytes: [1 << 20, 1 << 20],
        max_group_entries: 4_096,
        memory_budget,
        row_cache_bytes: 0,
        ..roomy()
    })))
}

fn checked(mut h: H) -> H {
    h.insert(0..CHECKED_ROWS);
    h.compact();
    let runs = h.f.lsm.load().version.rows().level(1).to_vec();
    assert_eq!(runs.len(), 1);
    let groups = runs[0].groups().unwrap();
    let g = &groups[0];
    assert!(g.dense() && g.entries == 3_000, "{g:?}");
    h
}

/// The only run of level 1, its file content, and chunk `c` of its group 0 (offset, length).
fn chunk_bytes(h: &H, c: ChunkId) -> (Handle, Vec<u8>, std::ops::Range<usize>) {
    let run = h.f.lsm.load().version.rows().level(1)[0].clone();
    let file = h.f.vfs.open(run.name()).unwrap().read_all().unwrap();
    let at = usize::try_from(run.chunk_offset(0, c)).unwrap();
    let len = run.groups().unwrap()[0].chunk_range(c).len();
    (run, file, at..at + len)
}

/// Rewrites chunk `c` of the level-1 run's group 0 with `edit` applied to its body, the CRC
/// recomputed (`reseal`) or kept (a structural violation).
fn plant(h: &H, c: ChunkId, reseal: bool, edit: impl FnOnce(&mut Vec<u8>)) {
    let (run, mut file, r) = chunk_bytes(h, c);
    let mut body = file[r.start..r.end - 4].to_vec();
    edit(&mut body);
    assert_eq!(body.len(), r.len() - 4, "a planted chunk keeps its length");
    if reseal {
        let crc = rizzdb_log::crc32c(&body);
        body.extend_from_slice(&crc.to_le_bytes());
    } else {
        body.extend_from_slice(&file[r.end - 4..r.end]);
    }
    file[r].copy_from_slice(&body);
    h.f.sim.overwrite(run.name(), file);
}

/// Slot `k` (column 0, `Int64`, NOT NULL, Delta2 over the keys 0..3 000) with a non-zero
/// padding bit in its `FOR_u64` block-offset header: every offset and value decodes identically
/// under a valid CRC, while full/fused canonicality checking fails with G7.
fn plant_low_base(h: &H) {
    plant(h, ChunkId::Slot(0), true, |b| {
        assert_eq!(b[..2], [rizzdb_lsm::encoding::Encoding::Delta2 as u8, 0]);
        let width = b[10];
        let n_offsets = usize::try_from(CHECKED_ROWS).unwrap().div_ceil(128) + 1;
        let used_bits = n_offsets * usize::from(width);
        assert_ne!(
            used_bits % 8,
            0,
            "offsets must have padding bits to corrupt"
        );
        let last_off_byte = 11 + rizzdb_lsm::colblock::packed_len(n_offsets, width) - 1;
        b[last_off_byte] |= 0x80;
    });
}

/// Slot `v` (column 1, `Text`, nullable: `row`'s 9 strings, NULL for keys ≡ 0 mod 5) as DICT
/// with every code 0: entries 1..9 unused under a valid CRC (G8 F).
fn plant_unused_entry(h: &H) {
    let q = (0..CHECKED_ROWS).filter(|k| k % 5 != 0).count();
    plant(h, ChunkId::Slot(1), true, |b| {
        assert_eq!(b[..2], [rizzdb_lsm::encoding::Encoding::Dict as u8, 1]);
        let codes = (q * 4).div_ceil(8);
        let n = b.len();
        assert_eq!(b[n - codes - 1], 4, "a code width of 4 for 9 entries");
        b[n - codes..].fill(0);
    });
}

/// Every chunk of a scan of `columns` (with `filter`) at the default `work_batch`: its rows,
/// or the error that ended the scan; and the scan's counters.
fn chunk_results(
    h: &H,
    columns: &[ColumnId],
    filter: &[ValueRange],
) -> (Vec<Result<usize>>, rizzdb_lsm::scan_stats::ScanStats) {
    rizzdb_lsm::scan_stats::capture_scan_stats(|| {
        let projection = Projection::Columns {
            def: &h.f.def,
            columns,
        };
        let mut s =
            h.f.lsm
                .scan(
                    ts(h.now),
                    ScanRequest {
                        range: RowIdRange::all(),
                        projection,
                        filter,
                        text_filters: &[],
                        json_filters: &[],
                        json_projs: &[],
                        resources: None,
                    },
                )
                .unwrap();
        let mut out = Vec::new();
        loop {
            match s.next_chunk(WORK_BOUND) {
                Ok(c) => {
                    out.push(Ok(c.fetched.into_batch().unwrap().len()));
                    if !c.more {
                        return out;
                    }
                }
                Err(e) => {
                    out.push(Err(e));
                    return out;
                }
            }
        }
    })
}

/// The rule an error names (`StorageCorrupted`'s reason holds it).
fn rule_of(r: &Result<usize>) -> String {
    match r {
        Err(rizzdb_core::Error::StorageCorrupted(c)) => c.reason.clone(),
        other => panic!("not a corruption: {other:?}"),
    }
}

const K: [ColumnId; 1] = [ColumnId::ZERO];
const V: [ColumnId; 1] = [ColumnId::new(1)];

/// R2-H1, R3-M2 (fails before: the A6a scan never folded a check): a chunk spanning three
/// `next_chunk` calls at the default `work_batch` is checked by its fused check at its last
/// slice. A non-minimal FOR base passes the earlier calls and fails G7 at the third; a DICT
/// chunk with unused entries fails G8; a violation in the filter column fails through
/// `select`; a gathered chunk ends with `fused_abandoned = 1` and no error.
#[test]
fn scan_fuses_the_check_across_slices() {
    // A sound table: every decoded chunk completes its check.
    let h = checked_table();
    let (results, s) = chunk_results(&h, &KV, &[]);
    let rows: Vec<usize> = results.into_iter().map(Result::unwrap).collect();
    assert_eq!(rows, [1_024, 1_024, 952]);
    assert_eq!(
        (
            s.values_checked_fused,
            s.values_checked_cached,
            s.fused_abandoned
        ),
        (2 * 3_000, 0, 0)
    );
    // A dense group: no sequences chunk; the two slots read and checked structurally once.
    let len = |c| {
        h.f.lsm.load().version.rows().level(1)[0].groups().unwrap()[0]
            .chunk_range(c)
            .len() as u64
    };
    assert_eq!(s.chunks_checked_structural, 2);
    assert_eq!(s.crc_bytes, len(ChunkId::Slot(0)) + len(ChunkId::Slot(1)));

    // G7: the earlier slices return `Ok`, the last one fails.
    let h = checked_table();
    plant_low_base(&h);
    let (results, s) = chunk_results(&h, &K, &[]);
    assert_eq!(results.len(), 3);
    assert!(
        matches!(results[..2], [Ok(1_024), Ok(1_024)]),
        "{results:?}"
    );
    assert!(rule_of(&results[2]).contains("G7"), "{results:?}");
    assert_eq!(s.values_checked_fused, 0);

    // G13: decrement the last Delta2 block's v0 by 1 (2 944 → 2 943, so the chunk's maximum is
    // 2 998 instead of 2 999 while every block stays canonical): the chunk's maximum no longer
    // matches the directory zone.
    let h = checked_table();
    plant(&h, ChunkId::Slot(0), true, |b| {
        let last_v0_at = b.len() - 17;
        let v0 = i64::from_le_bytes(b[last_v0_at..last_v0_at + 8].try_into().unwrap());
        assert_eq!(v0, 23 * 128);
        b[last_v0_at..last_v0_at + 8].copy_from_slice(&(v0 - 1).to_le_bytes());
    });
    let (results, _) = chunk_results(&h, &K, &[]);
    assert!(
        matches!(results[..2], [Ok(1_024), Ok(1_024)]),
        "{results:?}"
    );
    assert!(rule_of(&results[2]).contains("G13"), "{results:?}");

    // G8: an unused dictionary entry.
    let h = checked_table();
    plant_unused_entry(&h);
    let (results, _) = chunk_results(&h, &V, &[]);
    assert!(
        matches!(results[..2], [Ok(1_024), Ok(1_024)]),
        "{results:?}"
    );
    assert!(rule_of(&results[2]).contains("G8"), "{results:?}");

    // The filter column (`k`, read by `select` only): its fused check fails at the end.
    let h = checked_table();
    plant_low_base(&h);
    let every_key = keys_from(0);
    let (results, _) = chunk_results(&h, &V, std::slice::from_ref(&every_key));
    assert!(
        matches!(results[..2], [Ok(1_024), Ok(1_024)]),
        "{results:?}"
    );
    assert!(rule_of(&results[2]).contains("G7"), "{results:?}");

    // The dense counterpart (review of A7, 3): a filter keeping most rows of each slice
    // decodes `v` over the slice's range (step 2), folding its check: G8 at the last slice.
    let h = checked_table();
    plant_unused_entry(&h);
    let most_keys = ValueRange {
        column: ColumnId::ZERO,
        lower: Bound::Included(Value::Int64(100)),
        upper: Bound::Excluded(Value::Int64(2_900)),
    };
    let (results, _) = chunk_results(&h, &V, std::slice::from_ref(&most_keys));
    assert!(matches!(results[..2], [Ok(924), Ok(1_024)]), "{results:?}");
    assert!(rule_of(&results[2]).contains("G8"), "{results:?}");

    // A gathered chunk (`v` at the rows a filter keeps; since A7 the filter keeps fewer than
    // an eighth of each slice, so `v` is gathered): its check is abandoned, its planted
    // violation not reported (the chunk stays structurally checked); the filter's completes.
    let h = checked_table();
    plant_unused_entry(&h);
    let some_keys = ValueRange {
        column: ColumnId::ZERO,
        lower: Bound::Included(Value::Int64(100)),
        upper: Bound::Excluded(Value::Int64(200)),
    };
    let (results, s) = chunk_results(&h, &V, std::slice::from_ref(&some_keys));
    let rows: usize = results.into_iter().map(Result::unwrap).sum();
    assert_eq!(rows, 100);
    assert_eq!((s.fused_abandoned, s.values_checked_fused), (1, 3_000));
}

/// The structural check (G1, every chunk read from the file): a flipped bit in a middle value
/// of `k` under the old CRC fails the first call (without the CRC check the value would read
/// as another key, within the zone, and no other rule would see it).
#[test]
fn scan_rejects_a_chunk_that_fails_its_crc() {
    let h = checked_table();
    plant(&h, ChunkId::Slot(0), false, |b| {
        let mid = b.len() / 2;
        b[mid] ^= 1;
    });
    let (results, s) = chunk_results(&h, &K, &[]);
    assert_eq!(results.len(), 1, "{results:?}");
    assert!(rule_of(&results[0]).contains("G1"), "{results:?}");
    assert_eq!(
        s.chunks_checked_structural, 0,
        "the failed read is not counted"
    );
}

/// A scan of columns small against the block cache reads them through it (docs/internals/storage-and-wal.md,
/// amendment of 2026-12-05, a scan's chunks): the first scan reads each chunk, checks it in
/// full and leaves it; the next reads nothing from the file and returns the same rows. A
/// scan of more than a quarter of the cache reads as before, by the columns it asks for.
#[test]
fn a_scan_of_columns_small_against_the_cache_leaves_its_chunks() {
    let h = kept_table(LsmConfig::standard().memory_budget);
    let len = |c| {
        h.f.lsm.load().version.rows().level(1)[0].groups().unwrap()[0]
            .chunk_range(c)
            .len() as u64
    };
    let (k, v) = (len(ChunkId::Slot(0)), len(ChunkId::Slot(1)));
    let before = h.f.env.cache.stats();
    let (first, s) = chunk_results(&h, &KV, &[]);
    let rows: Vec<usize> = first.into_iter().map(Result::unwrap).collect();
    assert_eq!(rows, [1_024, 1_024, 952]);
    // Read once, fully checked: no structural or fused check.
    assert_eq!(
        (
            s.crc_bytes,
            s.chunks_checked_structural,
            s.values_checked_fused
        ),
        (k + v, 0, 0)
    );
    assert_eq!(s.values_checked_cached, 2 * 3_000);
    assert_eq!(h.f.env.cache.stats().inserts - before.inserts, 2);
    // The next scan, and a scan of one of the columns: no read.
    for columns in [&KV[..], &V[..]] {
        let (again, s) = chunk_results(&h, columns, &[]);
        let again: Vec<usize> = again.into_iter().map(Result::unwrap).collect();
        assert_eq!(again, rows);
        assert_eq!((s.crc_bytes, s.chunks_checked_structural), (0, 0));
    }
    assert_eq!(h.f.env.cache.stats().inserts - before.inserts, 2);
    // A point read finds the scan's chunks.
    let misses = h.f.env.cache.stats().misses;
    let id = row_id(h.f.lsm.load().version.rows().level(1)[0].groups().unwrap()[0].first_seq + 7);
    assert!(h.f.lsm.get(ts(h.now), id).unwrap().is_some());
    assert_eq!(h.f.env.cache.stats().misses, misses);

    // The room is a quarter of the block cache (`default_cache_ceiling`, ADR-0121): with room for
    // one column but not both, the scan of one is kept and the scan of both is not.
    assert!(k >= 12 && v >= 12, "{k} {v}");
    let cache_room_for = |budget: u64| {
        let cap = rizzdb_core::default_cache_ceiling(budget);
        let shards = rizzdb_lsm::cache::SHARDS as u64;
        ((cap / shards) * shards) / 4
    };
    let target_room = k.max(v) + (k + v - k.max(v)) / 2;
    let budget = target_room.saturating_mul(4).saturating_mul(10) / 9;
    let room = cache_room_for(budget);
    assert!(room >= k.max(v) && room < k + v, "{room} vs {k}, {v}");
    let h = kept_table(budget);
    assert_eq!(h.f.env.cache.scan_chunk_room(), room);
    for (columns, bytes, kept) in [
        (&K[..], k, true),
        (&V[..], v, true),
        (&KV[..], k + v, false),
    ] {
        let (results, s) = chunk_results(&h, columns, &[]);
        assert!(results.iter().all(Result::is_ok));
        assert_eq!(s.crc_bytes, bytes, "read from the file every time");
        assert_eq!(
            s.chunks_checked_structural,
            if kept { 0 } else { 2 },
            "{columns:?}"
        );
    }
    // Exactly the room: kept. Choose `room` divisible by `SHARDS * 9` so `budget = room * 40 / 9`
    // has `default_cache_ceiling(budget) == room * 4`, divisible by `SHARDS`.
    let align = (rizzdb_lsm::cache::SHARDS as u64) * 9;
    let room = (k + v).div_ceil(align) * align;
    let exact_budget = room * 40 / 9;
    assert_eq!(cache_room_for(exact_budget), room);
    let h = kept_table(exact_budget);
    assert_eq!(h.f.env.cache.scan_chunk_room(), room);
    let (_, s) = chunk_results(&h, &KV, &[]);
    assert_eq!(s.chunks_checked_structural, 0);
    // No columnar scan is kept where the cache says so (the tests of the scan's own checks).
    let h = checked_table();
    assert_eq!(h.f.env.cache.scan_chunk_room(), 0);
    let (_, s) = chunk_results(&h, &KV, &[]);
    assert_eq!(s.chunks_checked_structural, 2);
}

/// A corrupt chunk under a scan that keeps its chunks is the error of the read's full check,
/// at the first slice, and is not left in the cache: a flipped bit under the old CRC (G1),
/// and a non-minimal FOR base under a valid CRC (G7, which a scan's own read finds only at
/// the chunk's last slice).
#[test]
fn a_kept_scan_rejects_a_corrupt_chunk_at_its_read() {
    let budget = LsmConfig::standard().memory_budget;
    let h = kept_table(budget);
    plant(&h, ChunkId::Slot(0), false, |b| {
        let mid = b.len() / 2;
        b[mid] ^= 1;
    });
    for _ in 0..2 {
        let (results, _) = chunk_results(&h, &K, &[]);
        assert_eq!(results.len(), 1, "{results:?}");
        assert!(rule_of(&results[0]).contains("G1"), "{results:?}");
    }
    assert_eq!(h.f.env.cache.stats().inserts, 0);
    // The other column is sound and read.
    let (results, _) = chunk_results(&h, &V, &[]);
    assert!(results.iter().all(Result::is_ok));

    let h = kept_table(budget);
    plant_low_base(&h);
    for _ in 0..2 {
        let (results, _) = chunk_results(&h, &K, &[]);
        assert_eq!(results.len(), 1, "{results:?}");
        assert!(rule_of(&results[0]).contains("G7"), "{results:?}");
    }
    assert_eq!(h.f.env.cache.stats().inserts, 0);
}

/// The full check at cache insert: a point read inserts the chunks it reads fully checked, so
/// the planted G7 (which the structural check accepts) fails it.
#[test]
fn cache_insert_runs_the_full_check() {
    let h = checked_table();
    plant_low_base(&h);
    let id = row_id(h.f.lsm.load().version.rows().level(1)[0].groups().unwrap()[0].first_seq);
    let e = h.f.lsm.get(ts(h.now), id).unwrap_err();
    let rizzdb_core::Error::StorageCorrupted(c) = &e else {
        panic!("{e:?}")
    };
    let reason = &c.reason;
    assert!(reason.contains("G7"), "{reason}");
    // A sound table reads.
    let h = checked_table();
    assert!(h.f.lsm.get(ts(h.now), id).unwrap().is_some());
}

/// R3-M2: a scan dropped inside a chunk counts that chunk's live check as abandoned.
#[test]
fn dropped_stream_counts_live_fused_checks_as_abandoned() {
    let h = checked_table();
    let ((), s) = rizzdb_lsm::scan_stats::capture_scan_stats(|| {
        let projection = Projection::Columns {
            def: &h.f.def,
            columns: &KV,
        };
        let mut scan =
            h.f.lsm
                .scan(
                    ts(h.now),
                    ScanRequest {
                        range: RowIdRange::all(),
                        projection,
                        filter: &[],
                        text_filters: &[],
                        json_filters: &[],
                        json_projs: &[],
                        resources: None,
                    },
                )
                .unwrap();
        let c = scan.next_chunk(WORK_BOUND).unwrap();
        assert!(c.more);
    });
    assert_eq!(
        (s.fused_abandoned, s.values_checked_fused),
        (2, 0),
        "both slots' checks were live"
    );
}

/// R3-M2, R4-L3: a chunk peeked from the cache is already fully checked: decoded contiguously
/// to its end it counts its puts in `values_checked_cached`, with no fused check and no
/// structural read.
#[test]
fn cached_full_chunks_count_as_values_checked_cached() {
    let h = checked_table();
    // A point read fills the cache with the group's chunks it needs (both slots).
    let id = row_id(h.f.lsm.load().version.rows().level(1)[0].groups().unwrap()[0].first_seq + 7);
    assert!(h.f.lsm.get(ts(h.now), id).unwrap().is_some());
    let (results, s) = chunk_results(&h, &KV, &[]);
    assert_eq!(results.len(), 3);
    assert_eq!(
        (
            s.values_checked_cached,
            s.values_checked_fused,
            s.fused_abandoned,
            s.chunks_checked_structural,
            s.crc_bytes
        ),
        (2 * 3_000, 0, 0, 0, 0)
    );
    // A dense filter (review of A7, 3): both slots decoded contiguously over every slice, so
    // both cached chunks count.
    let most_keys = ValueRange {
        column: ColumnId::ZERO,
        lower: Bound::Included(Value::Int64(100)),
        upper: Bound::Unbounded,
    };
    let (_, s) = chunk_results(&h, &V, std::slice::from_ref(&most_keys));
    assert_eq!(
        (s.values_checked_cached, s.fused_abandoned),
        (2 * 3_000, 0),
        "the filter's and the output's chunks"
    );
    // A cached chunk read with a gap (a sparse filter's gathers, A7) counts nothing.
    let some_keys = ValueRange {
        column: ColumnId::ZERO,
        lower: Bound::Included(Value::Int64(100)),
        upper: Bound::Excluded(Value::Int64(200)),
    };
    let (_, s) = chunk_results(&h, &V, std::slice::from_ref(&some_keys));
    assert_eq!(
        (s.values_checked_cached, s.fused_abandoned),
        (3_000, 0),
        "the filter's chunk only"
    );
}

/// Review of A6b (4b): a cached chunk decoded with a gap counts nothing. A point read fills
/// the cache; a memtable entry inside the group is merged, so the slices after it start past
/// the cached chunk's next put: neither `values_checked_cached` (the chunks were never decoded
/// contiguously to their end) nor `fused_abandoned` (a cached chunk has no fused check) moves.
#[test]
fn a_cached_chunk_decoded_with_a_gap_counts_nothing() {
    let mut h = checked_table();
    let first = h.f.lsm.load().version.rows().level(1)[0].groups().unwrap()[0].first_seq;
    assert!(h.f.lsm.get(ts(h.now), row_id(first + 7)).unwrap().is_some());
    h.commit(vec![put(first + 1_500, row(1_500, 2))]);
    let (results, s) = chunk_results(&h, &KV, &[]);
    let rows: usize = results.into_iter().map(Result::unwrap).sum();
    assert_eq!(rows, 3_000);
    assert_eq!(s.rows_merged, 1);
    assert_eq!(
        (
            s.values_checked_cached,
            s.values_checked_fused,
            s.fused_abandoned,
            s.chunks_checked_structural
        ),
        (0, 0, 0, 0)
    );
}

// ---------------------------------------------------------------------------------------------
// Item A7: late materialization of a slice (the spec's "Late materialization of a slice").

/// Keys `[0, keep)`: the filter of the late-materialization tests.
fn keys_below(keep: i64) -> ValueRange {
    ValueRange {
        column: ColumnId::ZERO,
        lower: Bound::Included(Value::Int64(0)),
        upper: Bound::Excluded(Value::Int64(keep)),
    }
}

/// One compacted group of `rows` rows with `versions` versions each (`versions = 1`: a clean,
/// dense group, scanned in bulk; more: a local slice whose candidates are each row's newest
/// put, so `n = rows` and `R = (rows − 1) × versions + 1`); version `v` of key `k` is
/// `row(k, value(k, v))`.
fn versioned_group(rows: i64, versions: u64, value: impl Fn(i64, u64) -> u64) -> H {
    let mut h = H::single_run(4_096);
    let seqs: Vec<u64> = (0..rows).map(|_| h.sequence()).collect();
    for v in 0..versions {
        h.commit(
            seqs.iter()
                .zip(0..rows)
                .map(|(s, k)| put(*s, row(k, value(k, v))))
                .collect(),
        );
    }
    h.compact();
    let runs = h.f.lsm.load().version.rows().level(1).to_vec();
    assert_eq!(runs.len(), 1);
    let g = runs[0].groups().unwrap().to_vec();
    assert_eq!(g.len(), 1);
    assert_eq!(
        u64::from(g[0].entries),
        u64::try_from(rows).unwrap() * versions
    );
    h
}

/// Item A7 (finding M9; fails before: A6a decoded the filter over a bulk slice's range and
/// gathered every other slot, and gathered a local slice's filter): the exact
/// `values_decoded = F + Σ_{other output slots} (R if 8k ≥ R, else k)` (rule 2 as amended by
/// the coordinator in the review of A7), with `F = R` if `8n ≥ R` else `n`, and the exact
/// `filter_evaluations` (the non-NULL values of `R`, or of the `n` candidates), on both sides
/// and at the edge of each rule, on bulk and local slices, with and without the filter column
/// as an output (its kept values come from step 1, not counted again). The fold cases: a slot
/// decoded over a whole chunk's range completes its fused check, a gathered one is abandoned.
#[test]
#[allow(clippy::too_many_lines)]
fn late_materialization_decodes_the_kept_rows() {
    // (what, rows, versions, keep, n, R)
    let cases: [(&str, i64, u64, i64, u64, u64); 12] = [
        ("bulk, 8k = R: decoded", 800, 1, 100, 800, 800),
        ("bulk, 8k < R: gathered", 800, 1, 99, 800, 800),
        // Item 27a/2: the code-domain filter of a bulk slice, every row kept (whole) or one.
        ("bulk, every row kept: whole", 800, 1, 800, 800, 800),
        ("bulk, one row kept: gathered", 800, 1, 1, 800, 800),
        // Rule 1 at its edge: 8 rows of 9 versions, R = 7 × 9 + 1 = 64 = 8n; rule 2 at its
        // edge there too: 8k = R with every row kept, 8k = R − 8 with 7.
        ("local, 8n = R: selected, 8k = R: decoded", 8, 9, 8, 8, 64),
        ("local, 8n = R: selected, 8k < R: gathered", 8, 9, 7, 8, 64),
        // Past rule 1's edge: 9 rows of 9 versions, R = 8 × 9 + 1 = 73 = 8n + 1.
        ("local, 8n + 1 = R: gathered, 8k < R", 9, 9, 2, 9, 73),
        // Rule 2 near its edge with R = 159: 8 × 20 = 160 ≥ R, 8 × 19 = 152 < R.
        ("local, 8n ≥ R, 8k ≥ R: decoded", 80, 2, 20, 80, 159),
        ("local, 8n ≥ R, 8k < R: gathered", 80, 2, 19, 80, 159),
        // A6b's `8k ≥ n` would decode here (8 × 10 = n), the amended rule gathers.
        ("local, 8n ≥ R, 8k = n < R: gathered", 80, 2, 10, 80, 159),
        ("local, 8n < R, 8k = n: gathered", 80, 9, 10, 80, 712),
        (
            "local, 8n < R, every row kept: gathered",
            80,
            9,
            80,
            80,
            712,
        ),
    ];
    for (what, rows, versions, keep, n, r) in cases {
        let h = versioned_group(rows, versions, |k, v| {
            if v == 0 { u64::try_from(k).unwrap() } else { v }
        });
        let filter = keys_below(keep);
        let k = u64::try_from(keep).unwrap();
        let f = if 8 * n >= r { r } else { n };
        let other = if 8 * k >= r { r } else { k };
        let t = ts(h.now);
        // `v` alone (the filter slot `k` read for the filter only), then `k` and `v`.
        for columns in [&V[..], &KV[..]] {
            let (got, s) = counters(&h, t, columns, std::slice::from_ref(&filter), 1_000);
            assert_eq!(got.len(), usize::try_from(keep).unwrap(), "{what}");
            assert_eq!(s.values_decoded, f + other, "{what} {columns:?}");
            // `k` is NOT NULL: every value step 1 reads is tested once.
            assert_eq!(s.filter_evaluations, f, "{what} {columns:?}");
            assert_eq!(s.rows_examined, n, "{what}");
            // Fold cases (one chunk per slot; a check completes only over the whole chunk).
            let puts = u64::try_from(rows).unwrap() * versions;
            let whole = r == puts;
            let decoded_f = f == r && whole;
            let decoded_v = other == r && whole;
            let completed = u64::from(decoded_f) + u64::from(decoded_v);
            assert_eq!(
                s.values_checked_fused,
                completed * puts,
                "{what} {columns:?}"
            );
            assert_eq!(s.fused_abandoned, 2 - completed, "{what} {columns:?}");
        }
        // Without a filter (`k = n`): decoded over the range if `8n ≥ R`, else gathered at the
        // candidates.
        let (_, s) = counters(&h, t, &KV, &[], 1_000);
        let each = if 8 * n >= r { r } else { n };
        assert_eq!(s.values_decoded, 2 * each, "{what}, no filter");
    }

    // A filter on the nullable text column (review of A7, 1 and 4): version `v` of key `k` is
    // `row(k, 9k + v)`, NULL when `9k + v ≡ 0 (mod 5)`, so some rows' newest version is NULL.
    // NULL never passes, and only non-NULL values are evaluated: of `R` when step 1 decodes
    // (2 versions a row), of the candidates when it gathers (9 versions a row).
    let value = |k: i64, v: u64| u64::try_from(k).unwrap() * 9 + v;
    let text = ValueRange {
        column: ColumnId::new(1),
        // Every non-NULL text passes.
        lower: Bound::Included(Value::text("")),
        upper: Bound::Unbounded,
    };
    for (versions, decodes) in [(2u64, true), (9, false)] {
        let rows = 80i64;
        let h = versioned_group(rows, versions, value);
        let t = ts(h.now);
        // Put `p` of the range is key `p / V`'s version `V − 1 − p % V` (newest first).
        let r = (rows - 1) * i64::try_from(versions).unwrap() + 1;
        let v_of = |p: i64| {
            let vs = i64::try_from(versions).unwrap();
            value(p / vs, u64::try_from(vs - 1 - p % vs).unwrap())
        };
        let non_null = |ps: &mut dyn Iterator<Item = i64>| ps.filter(|p| v_of(*p) % 5 != 0).count();
        let newest: Vec<i64> = (0..rows)
            .map(|k| k * i64::try_from(versions).unwrap())
            .collect();
        let nulls = newest.iter().filter(|p| v_of(**p) % 5 == 0).count();
        assert!(nulls > 0, "some newest versions are NULL");
        let want_evals = if decodes {
            non_null(&mut (0..r))
        } else {
            non_null(&mut newest.iter().copied())
        };
        let (got, s) = counters(&h, t, &KV, std::slice::from_ref(&text), 1_000);
        assert_eq!(
            got.len(),
            80 - nulls,
            "every non-NULL newest version passes"
        );
        assert_eq!(
            s.filter_evaluations, want_evals as u64,
            "{versions} versions"
        );
        let f = if decodes { r } else { rows };
        let k = i64::try_from(got.len()).unwrap();
        let other = if 8 * k >= r { r } else { k };
        assert_eq!(
            s.values_decoded,
            u64::try_from(f + other).unwrap(),
            "{versions} versions"
        );
    }
}

/// Item A10b: the typed filter check (raw `i64` bounds, no `Value`) never passes a NULL of a
/// nullable `Int64` slot, whose stored placeholder lies inside the bounds: on bulk slices
/// (step 1 over the whole range, no mask), with the range's values decoded around a memtable
/// entry (a mask over the range), and both against the row oracle and the merge-all oracle.
#[test]
fn typed_filter_never_passes_a_null() {
    let mut d = def();
    d.columns.push(ColumnDef {
        name: "n".to_owned(),
        data_type: DataType::Int64,
        nullable: true,
    });
    let f = Fixture::with_def(
        LsmConfig {
            group_entries: [64, 64],
            group_bytes: [1 << 20, 1 << 20],
            max_group_entries: 64,
            ..roomy()
        },
        TableDef {
            storage: TableStorage::Column,
            ..d.clone()
        },
    );
    let r = RefAuthority::new(d, ts(0), 0, f.locks.clone()).with_batch(3);
    let mut h = H::over((f, r));
    let n_of = |k: i64| {
        if k % 3 == 0 {
            Value::Null
        } else {
            Value::Int64(k % 7 - 3)
        }
    };
    let rows = |ks: std::ops::Range<i64>, h: &H| -> Vec<RowMutation> {
        ks.map(|k| {
            let s = h.sequence();
            let base = row(k, u64::try_from(k).unwrap());
            let mut values = base.values().to_vec();
            values.push(n_of(k));
            put(s, Row::new(values))
        })
        .collect()
    };
    let muts = rows(0..300, &h);
    let inner = muts[150].row_id.sequence;
    h.commit(muts);
    h.compact();
    let cols = [ColumnId::ZERO, ColumnId::new(2)];
    let within = |lower, upper| ValueRange {
        column: ColumnId::new(2),
        lower: Bound::Included(Value::Int64(lower)),
        upper: Bound::Included(Value::Int64(upper)),
    };
    let check = |h: &H, what: &str| {
        let t = ts(h.now);
        for f in [within(i64::MIN, i64::MAX), within(-3, 3), within(0, 0)] {
            let (got, _) = counters(h, t, &cols, std::slice::from_ref(&f), 1_000);
            assert!(
                got.iter().all(|(_, v)| v[1] != Value::Null),
                "{what}: a NULL passed {f:?}"
            );
            let (merged, _) = scan(&h.f, t, &cols, std::slice::from_ref(&f), 1_000, true);
            assert_eq!(merged, got, "{what}: the merge-all oracle, {f:?}");
        }
        let (all, s) = counters(
            h,
            t,
            &cols,
            std::slice::from_ref(&within(i64::MIN, i64::MAX)),
            1_000,
        );
        assert_eq!(all.len(), 200, "{what}: every non-NULL row passes");
        s
    };
    let s = check(&h, "compacted");
    assert_eq!(s.groups_bulk, s.groups_total, "bulk slices");
    // A memtable entry inside a group: the slices around it are decoded with a mask.
    // Key 150's row is rewritten in the memtable (`n` stays NULL): a memtable entry inside a
    // group: merged or local there, the slices around it bulk.
    let mut values = row(150, 150).values().to_vec();
    values.push(Value::Null);
    h.commit(vec![put(inner, Row::new(values))]);
    let s = check(&h, "with a memtable entry");
    assert!(
        s.rows_merged + s.rows_local > 0,
        "the entry is merged or local: {s:?}"
    );
}

/// Review of A10b (M1): a clean group's slice is bounded by the chunk's remaining units
/// without adding them to its position, so `next_chunk(usize::MAX)` after a chunk that ended
/// inside a clean group returns every remaining row (the addition panicked in debug builds and
/// wrapped in release ones, dropping the rest of the table).
#[test]
fn a_huge_max_after_a_partial_clean_group_keeps_every_row() {
    let mut h = H::single_run(64);
    h.insert(0..50);
    h.compact();
    let t = ts(h.now);
    let projection = Projection::Columns {
        def: &h.f.def,
        columns: &KV,
    };
    let mut s =
        h.f.lsm
            .scan(
                t,
                ScanRequest {
                    range: RowIdRange::all(),
                    projection,
                    filter: &[],
                    text_filters: &[],
                    json_filters: &[],
                    json_projs: &[],
                    resources: None,
                },
            )
            .unwrap();
    let mut rows = Vec::new();
    let c = s.next_chunk(3).unwrap();
    rows.extend(c.fetched.into_batch().unwrap().rows());
    assert!(c.more);
    let c = s.next_chunk(usize::MAX).unwrap();
    rows.extend(c.fetched.into_batch().unwrap().rows());
    assert!(!c.more);
    assert_eq!(rows, want(&h.r, t, &KV, &[]));
}

/// The cache counters of one call of `f`.
fn cache_delta<R>(h: &H, f: impl FnOnce() -> R) -> (R, rizzdb_lsm::CacheStats) {
    let before = h.f.env.cache.stats();
    let r = f();
    let after = h.f.env.cache.stats();
    (
        r,
        rizzdb_lsm::CacheStats {
            filter_probes: after.filter_probes - before.filter_probes,
            column_values_decoded: after.column_values_decoded - before.column_values_decoded,
            chunks_read: after.chunks_read - before.chunks_read,
            ..after
        },
    )
}

/// Item A10c: on a compacted table (clean, dense groups) the fetch gathers every id: no
/// filter probe (the per-key path probes each run covering an id), and the per-key path's
/// `chunks_read` (one per touched group and slot) and `column_values_decoded` (ids × slots);
/// absent ids are omitted. Above the snapshot of a group's versions (`max_ts > at`), and with
/// a memtable entry, those ids go the per-key way and still answer alike.
#[test]
fn a_compacted_table_fetch_gathers_with_the_per_key_counters() {
    let mut h = H::new(16, 16);
    h.insert(0..100);
    h.compact();
    let t = ts(h.now);
    let ids: Vec<RowId> = (0..110).step_by(3).map(row_id).collect();
    let def = h.f.def.clone();
    let projection = Projection::Columns {
        def: &def,
        columns: &KV,
    };
    let (got, g) = cache_delta(&h, || {
        h.f.lsm
            .multi_get(t, &ids, projection, ReadCache::Fill, None)
            .unwrap()
    });
    let (per_key, p) = cache_delta(&h, || {
        h.f.lsm.multi_get_per_key(t, &ids, projection).unwrap()
    });
    let (got, per_key) = (got.into_batch().unwrap(), per_key.into_batch().unwrap());
    assert_eq!(got.rows(), per_key.rows());
    assert_eq!(
        got.row_ids.len(),
        34,
        "ids 0, 3, …, 99 present; 102 and above absent"
    );
    assert_eq!(g.filter_probes, 0, "every id gathered");
    assert!(p.filter_probes > 0);
    assert_eq!(
        (g.chunks_read, g.column_values_decoded),
        (p.chunks_read, p.column_values_decoded)
    );
    assert_eq!(g.column_values_decoded, 34 * 2);
    // A newer version of some rows in the memtable, and a read below the compacted versions.
    let s = h.r.allocate_sequence();
    assert_eq!(h.f.lsm.allocate_sequence(), s);
    h.commit(vec![
        put(3, row(3, 1)),
        put(30, row(30, 2)),
        put(s, row(500, 3)),
    ]);
    for t in [ts(h.now), ts(h.now - 1), ts(0)] {
        let mut ids: Vec<RowId> = (0..110).step_by(3).map(row_id).collect();
        ids.push(row_id(s));
        ids.sort_unstable();
        ids.dedup();
        let got =
            h.f.lsm
                .multi_get(t, &ids, projection, ReadCache::Fill, None)
                .unwrap()
                .into_batch()
                .unwrap();
        let per_key = h.f.lsm.multi_get_per_key(t, &ids, projection).unwrap();
        assert_eq!(got.rows(), per_key.into_batch().unwrap().rows(), "at {t}");
        assert_eq!(
            got.rows(),
            h.r.multi_get(t, &ids, projection, ReadCache::Fill, None)
                .unwrap()
                .into_batch()
                .unwrap()
                .rows(),
            "the reference at {t}"
        );
    }
}

/// Item A10c: a slot past a group's (a column added after its rows were written) reads the
/// column's default through the per-key path, a slot the definition drops reads NULL, and a
/// row written after the change (in the memtable) its own value, in id order with gathered rows.
#[test]
fn a_slot_past_the_groups_reads_the_default_and_a_dropped_slot_null() {
    let mut h = H::new(16, 16);
    h.insert(0..40);
    h.compact();
    let add = rizzdb_core::SchemaChange::AddColumn {
        column: ColumnDef {
            name: "n".to_owned(),
            data_type: DataType::Int64,
            nullable: true,
        },
        default: Value::Int64(7),
    };
    h.now += 1;
    let wide = h.f.def.evolve(&add, ts(h.now), 2).unwrap();
    h.f.lsm.schema_changed(&wide, ts(h.now));
    // Row 5 rewritten under the wide definition (in the memtable).
    let mut values = row(5, 5).values().to_vec();
    values.push(Value::Int64(-1));
    h.commit(vec![put(5, Row::new(values))]);
    let t = ts(h.now);
    let ids: Vec<RowId> = (0..40).map(row_id).collect();
    let n = ColumnId::new(2);
    for columns in [vec![ColumnId::ZERO, n], vec![n], vec![ColumnId::ZERO]] {
        let projection = Projection::Columns {
            def: &wide,
            columns: &columns,
        };
        let got =
            h.f.lsm
                .multi_get(t, &ids, projection, ReadCache::Fill, None)
                .unwrap()
                .into_batch()
                .unwrap();
        let per_key = h.f.lsm.multi_get_per_key(t, &ids, projection).unwrap();
        assert_eq!(
            got.rows(),
            per_key.into_batch().unwrap().rows(),
            "{columns:?}"
        );
        let at = columns.iter().position(|c| *c == n);
        for (id, values) in got.rows() {
            if let Some(i) = at {
                let want = if id == row_id(5) { -1 } else { 7 };
                assert_eq!(values[i], Value::Int64(want), "{id:?}");
            }
        }
    }
    let drop = rizzdb_core::SchemaChange::DropColumn {
        column: ColumnId::new(1),
    };
    h.now += 1;
    let narrow = wide.evolve(&drop, ts(h.now), 3).unwrap();
    h.f.lsm.schema_changed(&narrow, ts(h.now));
    let columns = [ColumnId::ZERO, ColumnId::new(1)];
    let projection = Projection::Columns {
        def: &narrow,
        columns: &columns,
    };
    let t = ts(h.now);
    let got =
        h.f.lsm
            .multi_get(t, &ids, projection, ReadCache::Fill, None)
            .unwrap()
            .into_batch()
            .unwrap();
    let per_key = h.f.lsm.multi_get_per_key(t, &ids, projection).unwrap();
    assert_eq!(got.rows(), per_key.into_batch().unwrap().rows());
    assert_eq!(got.row_ids.len(), 40);
    assert!(
        got.columns[1].validity().iter().all(|v| !v),
        "a dropped slot reads NULL"
    );
}

/// Item A10c: a level-0 group inside a deeper group's range splits that group's ids into two
/// stretches, each gathered in id order (no filter probe: every group is clean and dense);
/// a group of consecutive sequences holding a tombstone (neither clean nor dense: its slot
/// chunks hold the puts only) goes the per-key way, and its deleted id is absent.
#[test]
fn interleaved_groups_and_a_tombstone_group_fetch_in_id_order() {
    let mut h = H::new(16, 16);
    let seqs = h.insert(0..48);
    h.compact();
    // Seqs 5..9 rewritten: one level-0 group of four inside level 1's first group.
    h.commit(
        (5..9)
            .map(|i| put(seqs[i], row(i64::try_from(i).unwrap(), 1_000 + i as u64)))
            .collect(),
    );
    h.flush();
    let def = h.f.def.clone();
    let projection = Projection::Columns {
        def: &def,
        columns: &KV,
    };
    let ids: Vec<RowId> = seqs[..16].iter().map(|s| row_id(*s)).collect();
    let t = ts(h.now);
    let (got, d) = cache_delta(&h, || {
        h.f.lsm
            .multi_get(t, &ids, projection, ReadCache::Fill, None)
            .unwrap()
    });
    let got = got.into_batch().unwrap();
    let per_key = h.f.lsm.multi_get_per_key(t, &ids, projection).unwrap();
    assert_eq!(got.rows(), per_key.into_batch().unwrap().rows());
    assert_eq!(got.rows(), want(&h.r, t, &KV, &[])[..16].to_vec());
    assert_eq!(d.filter_probes, 0, "every id gathered");
    // Seqs 30, 31 and 33 rewritten and 32 deleted in one commit: a group of four consecutive
    // sequences and three puts.
    h.commit(vec![
        put(seqs[30], row(30, 2_030)),
        put(seqs[31], row(31, 2_031)),
        delete(seqs[32]),
        put(seqs[33], row(33, 2_033)),
    ]);
    h.flush();
    let groups: Vec<_> =
        h.f.lsm
            .load()
            .version
            .rows()
            .level(0)
            .iter()
            .flat_map(|r| r.groups().unwrap().to_vec())
            .collect();
    assert!(
        groups.iter().any(|m| !m.clean
            && m.puts < m.entries
            && m.last_seq - m.first_seq + 1 == u64::from(m.entries)),
        "a group of consecutive sequences with a tombstone: {groups:?}"
    );
    let ids: Vec<RowId> = seqs.iter().map(|s| row_id(*s)).collect();
    let t = ts(h.now);
    let got =
        h.f.lsm
            .multi_get(t, &ids, projection, ReadCache::Fill, None)
            .unwrap()
            .into_batch()
            .unwrap();
    let per_key = h.f.lsm.multi_get_per_key(t, &ids, projection).unwrap();
    assert_eq!(got.rows(), per_key.into_batch().unwrap().rows());
    assert_eq!(got.rows(), want(&h.r, t, &KV, &[]));
    assert_eq!(got.row_ids.len(), 47, "the deleted id is absent");
}

/// A fetch reads a group's missing chunks in one file read (the span covering them),
/// answers as the per-key path does, and still fully checks each chunk at cache insert. With
/// one chunk cached, the other is read alone. (A debug build also reads the group's sequences
/// for its cross-check, uncached: one more file read per fetch.)
#[test]
fn a_fetch_reads_a_groups_missing_chunks_in_one_file_read() {
    use rizzdb_core::profile::{self, Counter};
    let reads = |n: u64| n + u64::from(cfg!(debug_assertions));
    let h = checked_table();
    let first = h.f.lsm.load().version.rows().level(1)[0].groups().unwrap()[0].first_seq;
    let ids: Vec<RowId> = (0..40).map(|i| row_id(first + i * 70)).collect();
    let def = h.f.def.clone();
    let projection = Projection::Columns {
        def: &def,
        columns: &KV,
    };
    let t = ts(h.now);
    let (got, p) = profile::capture(|| {
        h.f.lsm
            .multi_get(t, &ids, projection, ReadCache::Fill, None)
            .unwrap()
    });
    assert_eq!(p.counter(Counter::FileReads), reads(1), "{p}");
    let per_key = h.f.lsm.multi_get_per_key(t, &ids, projection).unwrap();
    let (got, per_key) = (got.into_batch().unwrap(), per_key.into_batch().unwrap());
    assert_eq!(got.rows(), per_key.rows());
    assert_eq!(got.row_ids.len(), 40);

    // One slot cached: the other slot's chunk is read alone.
    let h = checked_table();
    let only_k = Projection::Columns {
        def: &def,
        columns: &K,
    };
    let (_, p) = profile::capture(|| {
        h.f.lsm
            .multi_get(t, &ids, only_k, ReadCache::Fill, None)
            .unwrap()
    });
    assert_eq!(p.counter(Counter::FileReads), reads(1), "{p}");
    let (got, p) = profile::capture(|| {
        h.f.lsm
            .multi_get(t, &ids, projection, ReadCache::Fill, None)
            .unwrap()
    });
    assert_eq!(p.counter(Counter::FileReads), reads(1), "{p}");
    assert_eq!(got.into_batch().unwrap().rows(), per_key.rows());

    // A chunk read in the coalesced span is fully checked: the planted G7 fails the fetch.
    let h = checked_table();
    plant_low_base(&h);
    let e =
        h.f.lsm
            .multi_get(t, &ids, projection, ReadCache::Fill, None)
            .unwrap_err();
    let rizzdb_core::Error::StorageCorrupted(c) = &e else {
        panic!("{e:?}")
    };
    let reason = &c.reason;
    assert!(reason.contains("G7"), "{reason}");
}

/// The scan's batches of `columns` at the newest snapshot, each with `max` rows at most.
fn batches(
    h: &H,
    columns: &[ColumnId],
    filter: &[ValueRange],
    max: usize,
) -> Vec<rizzdb_core::Batch> {
    let projection = Projection::Columns {
        def: &h.f.def,
        columns,
    };
    let mut s =
        h.f.lsm
            .scan(
                ts(h.now),
                ScanRequest {
                    range: RowIdRange::all(),
                    projection,
                    filter,
                    text_filters: &[],
                    json_filters: &[],
                    json_projs: &[],
                    resources: None,
                },
            )
            .unwrap();
    let mut out = Vec::new();
    loop {
        let c = s.next_chunk(max).unwrap();
        out.push(c.fetched.into_batch().unwrap());
        if !c.more {
            return out;
        }
    }
}

/// How many of `batches` hold column `i` as dictionary codes, and how many of those hold
/// strings outside their dictionary.
fn dict_batches(batches: &[rizzdb_core::Batch], i: usize) -> (usize, usize) {
    let mut dicts = 0;
    let mut with_extras = 0;
    for b in batches.iter().filter(|b| !b.is_empty()) {
        if let rizzdb_core::ColumnVec::Dict(d) = b.columns[i].data() {
            dicts += 1;
            with_extras += usize::from(!d.extra().is_empty());
        }
    }
    (dicts, with_extras)
}

/// The scan of every column set, filter and batch size equals the reference; returns the
/// batches of `[k, v]` without a filter at the largest size.
fn assert_text_scans(h: &H) -> Vec<rizzdb_core::Batch> {
    let t = ts(h.now);
    let mut filters = filters();
    // A range between two entries of the dictionary, and one below every entry.
    filters.push(vec![ValueRange {
        column: ColumnId::new(1),
        lower: Bound::Excluded(Value::text("xx")),
        upper: Bound::Included(Value::text("xxxxx")),
    }]);
    filters.push(vec![ValueRange {
        column: ColumnId::new(1),
        lower: Bound::Unbounded,
        upper: Bound::Excluded(Value::text("a")),
    }]);
    for columns in [
        vec![ColumnId::ZERO, ColumnId::new(1)],
        vec![ColumnId::new(1)],
    ] {
        for filter in &filters {
            let want = want(&h.r, t, &columns, filter);
            for max in [1, 7, 1_000, 100_000] {
                let rows: Vec<_> = batches(h, &columns, filter, max)
                    .iter()
                    .flat_map(rizzdb_core::Batch::rows)
                    .collect();
                assert_eq!(rows, want, "{columns:?} {filter:?} max {max}");
            }
        }
    }
    batches(h, &KV, &[], 100_000)
}

/// A Text slot stored as DICT is scanned as dictionary codes (a `Dict` column over the
/// chunk's entries), with NULLs, with the filter on the text column or on the key, at every
/// batch size; rows of the memtable are added by value to the same column, and a group under
/// newer versions is read by value.
#[test]
fn slow_dict_chunks_scan_as_dictionary_columns() {
    let mut h = checked_table();
    let all = assert_text_scans(&h);
    assert_eq!(all.len(), 1);
    assert_eq!(
        dict_batches(&all, 1),
        (1, 0),
        "codes of the chunk's dictionary alone"
    );
    let rizzdb_core::ColumnVec::Dict(d) = all[0].columns[1].data() else {
        unreachable!()
    };
    assert_eq!(d.code_count(), 9, "row's 9 strings, the empty one included");
    for max in [7, 1_000] {
        let b = batches(&h, &V, std::slice::from_ref(&long_text()), max);
        let (dicts, extras) = dict_batches(&b, 0);
        assert!(dicts > 0 && extras == 0, "max {max}: {dicts} {extras}");
    }

    // New rows in the memtable after the group: strings of the dictionary, NULLs and one
    // string outside it, added by value to the column of codes.
    h.insert(3_000..3_050);
    let s = h.sequence();
    let outside = Row::new(vec![Value::Int64(3_050), Value::text("outside")]);
    h.commit(vec![put(s, outside)]);
    let all = assert_text_scans(&h);
    assert_eq!(dict_batches(&all, 1), (1, 1));

    // Newer versions over the group's rows: every row is the winner of a merge, emitted by
    // value (the column is plain text again).
    let mut muts = Vec::new();
    for s in (0..3_000_u64).step_by(7) {
        muts.push(put(s, row(i64::try_from(s).unwrap(), s + 3)));
    }
    muts.push(put(
        11,
        Row::new(vec![Value::Int64(11), Value::text("other")]),
    ));
    h.commit(muts);
    assert_text_scans(&h);
}

/// Row groups with different dictionaries (and a group stored PLAIN): a chunk that holds a
/// group's codes ends at the group's end, so each dictionary's rows are a batch of codes; a
/// chunk of plain strings goes on into the next group, whose values it takes by value.
#[test]
fn a_batch_over_groups_with_different_dictionaries() {
    let mut h = H::new(32, 32);
    // Groups of 32 rows (a chunk of codes ends at a group's end from 128 rows on): the first of two strings, the second of two others, the third of
    // distinct strings (no dictionary pays), the fourth of the first two again.
    let text = |k: i64| match k / 32 {
        0 => format!("a{}", k % 2),
        1 => format!("b{}", k % 2),
        2 => format!("distinct-{k:05}"),
        _ => format!("a{}", k % 2),
    };
    let mut muts = Vec::new();
    for k in 0..128_i64 {
        let s = h.sequence();
        let v = if k % 11 == 0 {
            Value::Null
        } else {
            Value::text(&text(k))
        };
        muts.push(put(s, Row::new(vec![Value::Int64(k), v])));
    }
    h.commit(muts);
    h.compact();
    let groups: usize =
        h.f.lsm
            .load()
            .version
            .rows()
            .level(1)
            .iter()
            .map(|r| r.groups().unwrap().len())
            .sum();
    assert_eq!(groups, 4);
    let all = assert_text_scans(&h);
    assert_eq!(
        all.len(),
        3,
        "the two dictionaries' groups, then the plain one's and the last"
    );
    assert_eq!(dict_batches(&all, 1), (2, 0));
    // Per group: a batch of each group alone is its dictionary's codes, or plain strings.
    let per_group = batches(&h, &V, &[], 32);
    assert_eq!(dict_batches(&per_group, 0), (3, 0), "{}", per_group.len());
}

/// A dictionary is built once the scan has read a quarter as many of the slot's values in the
/// group as the dictionary has entries: a selective read of a slot with many distinct values builds
/// its few values, a scan of the group changes to codes on the way.
#[test]
fn a_large_dictionary_is_built_only_for_as_many_values() {
    let mut h = H::new(4_096, 4_096);
    let mut muts = Vec::new();
    for k in 0..3_000_i64 {
        let s = h.sequence();
        let v = Value::text(&format!("t{:03}", k % 500));
        muts.push(put(s, Row::new(vec![Value::Int64(k), v])));
    }
    h.commit(muts);
    h.compact();
    let all = assert_text_scans(&h);
    assert_eq!(dict_batches(&all, 1), (1, 0), "the slot is stored as DICT");
    let few = batches(&h, &KV, std::slice::from_ref(&keys_below(10)), 1_000);
    assert_eq!(few.iter().map(rizzdb_core::Batch::len).sum::<usize>(), 10);
    assert_eq!(dict_batches(&few, 1), (0, 0), "ten values of 500 entries");
    let steps = batches(&h, &V, &[], 100);
    assert_eq!(
        dict_batches(&steps, 0),
        (29, 0),
        "codes from the second batch on"
    );
}

/// A second filter is tested over the rows the first one kept: decoded over the slice's put
/// range when an eighth of it or more is kept, gathered at the kept rows otherwise; a filter
/// column that is an output is not decoded again.
#[test]
fn a_second_filter_tests_the_rows_the_first_kept() {
    let h = versioned_group(1_000, 1, |k, _| u64::try_from(k).unwrap());
    let t = ts(h.now);
    let non_null = |keys: i64| u64::try_from((0..keys).filter(|k| k % 5 != 0).count()).unwrap();
    // The key range through the unpack loop (1 000 values tested), 500 rows kept; the text
    // decoded over the range.
    let dense = [keys_below(500), long_text()];
    let (rows, s) = counters(&h, t, &K, &dense, 10_000);
    assert!(!rows.is_empty());
    assert_eq!(
        (s.values_decoded, s.filter_evaluations),
        (2_000, 1_000 + non_null(1_000))
    );
    // 100 rows kept: the text gathered at them.
    let sparse = [keys_below(100), long_text()];
    let (rows, s) = counters(&h, t, &K, &sparse, 10_000);
    assert!(!rows.is_empty());
    assert_eq!(
        (s.values_decoded, s.filter_evaluations),
        (1_100, 1_000 + non_null(100))
    );
    // The text first, the keys over its kept rows; both are outputs, read once each.
    let text_first = [long_text(), keys_below(100)];
    let (rows, s) = counters(&h, t, &KV, &text_first, 10_000);
    assert!(!rows.is_empty());
    assert_eq!(
        (s.values_decoded, s.filter_evaluations),
        (2_000, non_null(1_000) + 1_000)
    );
    // No row passes the first: the second reads nothing.
    let none = [keys_below(0), long_text()];
    let (rows, s) = counters(&h, t, &KV, &none, 10_000);
    assert!(rows.is_empty());
    assert_eq!(s.values_decoded, 0, "{s:?}");
}

/// A chunk of dictionary codes ends at the group's end: the
/// next group's dictionary is another, and its rows start the next chunk as codes. A scan
/// without a dictionary column fills its chunk across groups.
#[test]
fn slow_a_chunk_of_codes_ends_at_its_group() {
    let mut h = H::new(2_048, 2_048);
    h.insert(0..6_144);
    h.compact();
    let groups: usize =
        h.f.lsm
            .load()
            .version
            .rows()
            .level(1)
            .iter()
            .map(|r| r.groups().unwrap().len())
            .sum();
    assert_eq!(groups, 3);
    let coded = batches(&h, &KV, &[], 100_000);
    let sizes: Vec<usize> = coded.iter().map(rizzdb_core::Batch::len).collect();
    assert_eq!(sizes, [2_048, 2_048, 2_048]);
    assert_eq!(dict_batches(&coded, 1), (3, 0));
    // Chunks that do not divide a group: its last rows are a short chunk of codes, and no
    // batch holds a string outside its dictionary.
    let coded = batches(&h, &KV, &[], 1_000);
    let sizes: Vec<usize> = coded.iter().map(rizzdb_core::Batch::len).collect();
    assert_eq!(sizes, [1_000, 1_000, 48].repeat(3));
    assert_eq!(dict_batches(&coded, 1), (9, 0));
    let keys = batches(&h, &K, &[], 100_000);
    assert_eq!(keys.len(), 1);
    assert_text_scans(&h);
}
