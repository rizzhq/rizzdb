//! Table-columns scan over run format 2 through the engine:
//! own writes over bulk slices, dropped and added slots as constants, and the scan's
//! memory bound with tiny groups (counting allocator, sampled between batches). Each result is compared with a reference
//! engine fed the same history, and with the merge-all oracle (`with_merge_all_scan`).

#![allow(clippy::unwrap_used)]

use std::alloc::System;
use std::ops::Bound;
use std::sync::Arc;

use rizzdb_core::{
    ColumnDef, ColumnId, CountingAlloc, DataType, Row, TableDefInput, TableId, Timestamp, Value,
    ValueRange,
};
use rizzdb_log::{SimVfs, Vfs};
use rizzdb_lsm::colblock::ColumnSpec;
use rizzdb_lsm::group::{ChunkId, GroupBuilder};
use rizzdb_txn::{Engine, EngineConfig, LsmConfig, RowStorage, TestHooks, capture_scan_stats};

#[global_allocator]
static GLOBAL: CountingAlloc<System> = CountingAlloc::new();

fn shared(vfs: &SimVfs) -> Arc<dyn Vfs> {
    Arc::new(vfs.clone())
}

fn table(slots: usize) -> TableDefInput {
    TableDefInput {
        name: rizzdb_core::ObjectName::in_public("t"),
        columns: (0..slots)
            .map(|c| ColumnDef {
                name: format!("c{c}"),
                data_type: DataType::Int64,
                nullable: c > 0,
            })
            .collect(),
        primary_key: vec![ColumnId::ZERO],
    }
}

fn config(storage: RowStorage, lsm: LsmConfig) -> EngineConfig {
    EngineConfig {
        row_storage: storage,
        lsm,
        maintenance: rizzdb_txn::Maintenance::Manual,
        ..EngineConfig::default()
    }
}

/// A column engine (tiny groups) and a reference engine, one table each.
fn engines(slots: usize) -> (Engine, Engine, TableId) {
    engines_with(slots, TestHooks::default().work_batch)
}

/// [`engines`] with the column engine's `work_batch` (its scan chunks) set.
fn engines_with(slots: usize, work_batch: usize) -> (Engine, Engine, TableId) {
    engines_of(slots, work_batch, true)
}

/// [`engines`] whose scans leave no chunk in the block cache: every scan reads its chunks
/// from the files.
fn engines_reading(slots: usize) -> (Engine, Engine, TableId) {
    engines_of(slots, TestHooks::default().work_batch, false)
}

fn engines_of(slots: usize, work_batch: usize, scan_chunks: bool) -> (Engine, Engine, TableId) {
    let mut lsm = LsmConfig::tiny();
    lsm.group_entries = [16, 16];
    lsm.scan_chunks = scan_chunks;
    let e = Engine::create(
        Arc::new(SimVfs::new(1)),
        EngineConfig {
            test: TestHooks {
                work_batch,
                ..TestHooks::default()
            },
            ..config(RowStorage::Column, lsm)
        },
    )
    .unwrap();
    let r = Engine::create(
        Arc::new(SimVfs::new(2)),
        config(RowStorage::Reference, LsmConfig::default()),
    )
    .unwrap();
    let (t, _) = e.create_table(table(slots)).unwrap();
    r.create_table(table(slots)).unwrap();
    (e, r, t)
}

fn row(k: i64, slots: usize) -> Row {
    Row::new(
        (0..slots)
            .map(|c| Value::Int64(k * 10 + c as i64))
            .collect(),
    )
}

/// Inserts `keys` in one commit on each engine.
fn insert(engines: [&Engine; 2], t: TableId, keys: std::ops::Range<i64>, slots: usize) {
    for e in engines {
        let mut tx = e.begin();
        for k in keys.clone() {
            let _ = tx.insert(t, row(k, slots)).unwrap();
        }
        tx.commit().unwrap();
    }
}

/// R3-H1 and the overlay rule: a transaction's own writes (an update, a delete, an insert) over
/// a compacted table's bulk slices read as the reference's with the same writes.
#[test]
fn own_writes_over_bulk_slices() {
    // Review of A6a (4): small scan chunks too, so own writes fall inside, between and at the
    // ends of chunks.
    for work_batch in [1, 3, 17, TestHooks::default().work_batch] {
        own_writes_over_bulk_slices_at(work_batch);
    }
}

fn own_writes_over_bulk_slices_at(work_batch: usize) {
    let (e, r, t) = engines_with(3, work_batch);
    insert([&e, &r], t, 0..80, 3);
    e.checkpoint_flushing().unwrap();
    e.lsm_compact_all(t).unwrap();
    let cols = [ColumnId::ZERO, ColumnId::new(2)];
    let filter = ValueRange {
        column: ColumnId::new(2),
        lower: Bound::Included(Value::Int64(102)),
        upper: Bound::Excluded(Value::Int64(700)),
    };
    let mut results = Vec::new();
    for engine in [&e, &r] {
        let mut tx = engine.begin();
        let (id, _) = tx.get_by_pk(t, &[Value::Int64(170)]).unwrap().unwrap();
        tx.update(
            t,
            id,
            Row::new(vec![Value::Int64(170), Value::Null, Value::Int64(650)]),
        )
        .unwrap();
        let (id, _) = tx.get_by_pk(t, &[Value::Int64(400)]).unwrap().unwrap();
        tx.delete(t, id).unwrap();
        let _ = tx.insert(t, row(500, 3)).unwrap();
        let all = tx.scan_table_columns(t, &cols, &[]).unwrap().rows();
        let some = tx
            .scan_table_columns(t, &cols, std::slice::from_ref(&filter))
            .unwrap()
            .rows();
        results.push((all, some));
    }
    assert_eq!(results[0], results[1], "work_batch {work_batch}");
    let ((), s) = capture_scan_stats(|| {
        e.begin_read_only()
            .scan_table_columns(t, &cols, &[])
            .unwrap();
    });
    assert_eq!(
        (s.rows_bulk, s.rows_merged),
        (80, 0),
        "bulk slices underneath"
    );
}

/// A filter on a slot a group does not hold (added later: its default) or
/// on a dropped slot (`Null`) is a constant for the group: an isolated group it excludes is
/// skipped without a chunk read, one it admits is bulk with the constant.
#[test]
fn dropped_and_added_slots_skip_as_constants() {
    let (e, r, t) = engines(2);
    insert([&e, &r], t, 0..48, 2);
    e.checkpoint_flushing().unwrap();
    e.lsm_compact_all(t).unwrap();
    for engine in [&e, &r] {
        engine
            .add_column(
                t,
                ColumnDef {
                    name: "n".to_owned(),
                    data_type: DataType::Int64,
                    nullable: false,
                },
                Value::Int64(-1),
            )
            .unwrap();
    }
    let cols = [ColumnId::ZERO, ColumnId::new(2)];
    let filter_on = |v: i64| ValueRange {
        column: ColumnId::new(2),
        lower: Bound::Included(Value::Int64(v)),
        upper: Bound::Included(Value::Int64(v)),
    };
    let read = |engine: &Engine, f: &ValueRange| {
        engine
            .begin_read_only()
            .scan_table_columns(t, &cols, Some(f).map_or(&[][..], std::slice::from_ref))
            .unwrap()
            .rows()
    };
    // The default -1: every old row matches, as a constant (no chunk of slot 2 exists).
    let ((), s) =
        capture_scan_stats(|| assert_eq!(read(&e, &filter_on(-1)), read(&r, &filter_on(-1))));
    assert_eq!(s.rows_bulk, 48);
    assert_eq!(s.rows_emitted, 48);
    // Another value: every group excluded by the constant, skipped whole.
    let ((), s) = capture_scan_stats(|| assert!(read(&e, &filter_on(5)).is_empty()));
    assert_eq!(s.groups_skipped, s.groups_total);
    assert_eq!((s.chunks_read, s.rows_skipped), (0, 48));
    // A dropped slot reads NULL: a filter on it (here `c1 IS` any value) excludes every group.
    for engine in [&e, &r] {
        engine.drop_column(t, ColumnId::new(1)).unwrap();
    }
    let on_c1 = ValueRange {
        column: ColumnId::new(1),
        lower: Bound::Unbounded,
        upper: Bound::Unbounded,
    };
    let rows = |engine: &Engine| {
        engine
            .begin_read_only()
            .scan_table_columns(t, &[ColumnId::ZERO], std::slice::from_ref(&on_c1))
            .unwrap()
            .rows()
    };
    let ((), s) = capture_scan_stats(|| assert_eq!(rows(&e), rows(&r)));
    assert_eq!(
        (s.groups_skipped, s.chunks_read, s.rows_emitted),
        (s.groups_total, 0, 0)
    );
    // The oracle agrees.
    assert_eq!(
        rizzdb_txn::testing::with_merge_all_scan(|| rows(&e)),
        rows(&r)
    );
}

/// R4-L9 (item A6a's case of `scan_memory_is_bounded`): 21 sources (a memtable and 20 level-0
/// runs, each holding every row: all merged, winners waiting in every source's group) of tiny
/// groups (deep `group_bytes` 4 KiB, 8 slots), scanned in chunks of 16: the scan holds one
/// group's needed chunks per source and one output chunk, within
/// `21 × (4 096 + 66) + 16 × 32 + 65 536` bytes.
#[test]
fn scan_memory_is_bounded_with_tiny_groups() {
    let slots = 8;
    let mut lsm = LsmConfig::tiny();
    lsm.l0_trigger = 1_000;
    lsm.l0_stop = 1_000;
    lsm.max_frozen = 1_000;
    // Item A6b: no block cache, so every chunk the scan holds is its own (the updates' point
    // reads would otherwise cache them, outside the count).
    lsm.block_cache = false;
    let cfg = EngineConfig {
        // Item A6b: batches of a chunk's size, so batches are returned (and the heap sampled)
        // while the sources hold their groups, not only once the scan has ended.
        stream_batch_rows: 16,
        test: TestHooks {
            work_batch: 16,
            ..TestHooks::default()
        },
        ..config(RowStorage::Column, lsm)
    };
    let vfs = SimVfs::new(3);
    let e = Engine::create(shared(&vfs), cfg.clone()).unwrap();
    let (t, _) = e.create_table(table(slots)).unwrap();
    // Round 0 inserts 160 rows; round `r` updates the keys with `k % 20 ≥ r` (review of
    // A6a, 3, and of A6b, 1): every level-0 run decides rows (its slot chunks are read in each
    // of its groups) and shares rows with older runs (merged), and run 0 has 10 groups.
    let n = 160;
    let mut ids = Vec::new();
    for round in 0..20 {
        let mut tx = e.begin();
        for k in 0..n {
            if round == 0 {
                ids.push(tx.insert(t, row(k, slots)).unwrap());
            } else if updated_in(k, round) {
                let mut values = row(k, slots).values().to_vec();
                values[7] = Value::Int64(round);
                tx.update(t, ids[usize::try_from(k).unwrap()], Row::new(values))
                    .unwrap();
            }
        }
        tx.commit().unwrap();
        e.checkpoint_flushing().unwrap();
    }
    let mut tx = e.begin();
    tx.update(t, ids[7], row(7, slots)).unwrap();
    tx.commit().unwrap();
    assert_eq!(e.lsm_status(t).unwrap().row_runs[0], 20);
    let groups = groups_per_run(&e, t);
    assert!(
        groups.iter().filter(|g| **g > 1).count() >= 10,
        "{groups:?}"
    );
    let cols = [ColumnId::ZERO, ColumnId::new(7)];
    // The heap the stream holds between its batches (its sources' chunks and its state),
    // sampled after each batch is dropped.
    let (rows, peak, stats) = stream_peak(&e, t, &cols);
    assert!(
        stats.rows_merged > 0 && stats.rows_merged < 160,
        "{}",
        stats.line()
    );
    assert_eq!(rows, 160);
    // Exact realloc accounting via `CountingAlloc::live()` includes `Vec` growth deltas omitted
    // by `stats_alloc`'s `bytes_allocated - bytes_deallocated`; `tight` remains the structural bound.
    let limit = 21 * (4_096 + 66) + 16 * 32 + 72 * 1024;
    let tight = chunk_bound(&e, t, &cols, PER_CHUNK) + SCAN_STATE;
    println!("tiny groups: scan held {peak} bytes at most, from the chunks {tight}, limit {limit}");
    assert!(peak <= limit, "scan peak {peak} above {limit}");
    assert!(
        peak <= tight,
        "scan peak {peak} above the chunks' bound {tight}"
    );
}

/// Bytes a held chunk costs beyond its encoded length (its `Arc`s, the decoded chunk's
/// structures and its validity rank), and the scan's and the stream's own state between
/// batches (sources, heads, an empty batch): measured, with margin (review of A6b, 1).
const PER_CHUNK: i64 = 256;
const SCAN_STATE: i64 = 24 << 10;

/// A wide value of slot `c` of key `k` at `round` (about 8 encoded bytes per value).
fn wide(k: i64, round: i64, c: usize) -> Value {
    let x = (k as u64)
        .wrapping_mul(0x9E37_79B9_7F4A_7C15)
        .wrapping_add((round as u64) << 40)
        .wrapping_add(c as u64);
    Value::Int64((x >> 2) as i64)
}

fn wide_row(k: i64, round: i64, slots: usize) -> Row {
    Row::new(
        (0..slots)
            .map(|c| {
                if c == 0 {
                    Value::Int64(k)
                } else {
                    wide(k, round, c)
                }
            })
            .collect(),
    )
}

/// The heap a stream of `cols` holds between its batches (sampled after each batch is
/// dropped), its rows and its counters.
fn stream_peak(e: &Engine, t: TableId, cols: &[ColumnId]) -> (usize, i64, rizzdb_txn::ScanStats) {
    let tx = e.begin_read_only();
    let base = GLOBAL.live() as i64;
    let ((rows, peak), stats) = capture_scan_stats(|| {
        let mut stream = tx.table_columns(t, cols, &[]).unwrap();
        let mut rows = 0;
        let mut peak = 0i64;
        for batch in stream.by_ref() {
            rows += batch.unwrap().len();
            peak = peak.max(GLOBAL.live() as i64 - base);
        }
        (rows, peak)
    });
    (rows, peak, stats)
}

/// Review of A6b (1), updated for cluster-column read coalescing: the bound from the real
/// chunks. A source holds one loaded group at a time plus bounded raw bytes prefetched for
/// remaining groups of the current multi-group cluster (at most
/// `RunHandle::CLUSTER_READ_MAX_BYTES` across all sources). A scan that kept a group or
/// cluster it left (a leak) holds more.
fn chunk_bound(e: &Engine, t: TableId, cols: &[ColumnId], per_chunk: i64) -> i64 {
    let runs = e.lsm_row_runs(t).unwrap();
    let per_source_cap =
        i64::try_from(rizzdb_lsm::RunHandle::CLUSTER_READ_MAX_BYTES / runs.len().max(1)).unwrap();
    let group_bytes = |g: &rizzdb_lsm::group::GroupMeta| -> i64 {
        let mut ids = vec![ChunkId::Sequences, ChunkId::Timestamps, ChunkId::Kinds];
        ids.extend(
            cols.iter()
                .filter(|c| c.index() < usize::from(g.slots))
                .map(|c| ChunkId::Slot(u16::try_from(c.index()).unwrap())),
        );
        ids.iter()
            .map(|c| i64::try_from(g.chunk_range(*c).len()).unwrap() + per_chunk)
            .sum::<i64>()
    };
    runs.iter()
        .map(|run| {
            let groups = run.groups().unwrap();
            let mut max_cluster = 0i64;
            let mut g_idx = 0;
            while g_idx < groups.len() {
                let end = groups.cluster_bounds(g_idx).map_or(g_idx + 1, |r| r.end);
                let mut loaded_max = 0i64;
                let mut cluster_sum = 0i64;
                for m in &groups[g_idx..end] {
                    let gb = group_bytes(m);
                    loaded_max = loaded_max.max(gb);
                    cluster_sum += gb;
                }
                let prefetched = (cluster_sum - loaded_max).min(per_source_cap);
                max_cluster = max_cluster.max(loaded_max + prefetched);
                g_idx = end;
            }
            max_cluster
        })
        .sum()
}

/// Groups per run of `t` (each case needs several per source).
fn groups_per_run(e: &Engine, t: TableId) -> Vec<usize> {
    e.lsm_row_runs(t)
        .unwrap()
        .iter()
        .map(|r| r.group_count())
        .collect()
}

/// The newest version of key `k` lies in round `k % 20`: round 0 inserts every key, round
/// `r` updates the keys with `k % 20 ≥ r`. Every level-0 run holds rows it alone decides, and
/// rows older runs hold too (merged).
fn updated_in(k: i64, round: i64) -> bool {
    k % 20 >= round
}

/// R3-M3, item A6b (`scan_memory_is_bounded`, the deep case): 21 deep sources (a memtable and
/// 20 level-0 runs, each holding every row, so every row is merged across all of them), 8
/// `Int64` slots, `group_bytes` 512 KiB, chunks of 1 024 rows, two output slots: the scan holds
/// at most one group's needed chunks per source and one output chunk, within
/// `21 × (524 288 + 66) + 1 024 × 32 + 65 536` bytes (≈ 11.11 MB).
#[test]
fn slow_scan_memory_is_bounded_with_deep_sources() {
    let slots = 8;
    let mut lsm = LsmConfig::standard();
    lsm.group_entries = [256, 256];
    lsm.group_bytes = [512 << 10, 512 << 10];
    lsm.l0_trigger = 1_000;
    lsm.l0_stop = 1_000;
    lsm.max_frozen = 1_000;
    lsm = lsm.with_memtable_bytes(256 << 20);
    let vfs = SimVfs::new(5);
    let cfg = config(RowStorage::Column, lsm);
    let e = Engine::create(shared(&vfs), cfg.clone()).unwrap();
    let (t, _) = e.create_table(table(slots)).unwrap();
    // 3 000 rows; round `r` updates the keys with `k % 20 ≥ r` (review of A6b, 1): every run
    // decides rows and shares rows with older runs. Groups close at 256 entries (≈ 17 KB of 8
    // wide slots), so the runs hold 1 to 12 groups each and the debug build stays quick; the
    // 512 KiB target only bounds the spec's limit from above.
    let n = 3_000;
    let mut ids = Vec::new();
    for round in 0..20 {
        let mut tx = e.begin();
        for k in 0..n {
            if round == 0 {
                ids.push(tx.insert(t, wide_row(k, round, slots)).unwrap());
            } else if updated_in(k, round) {
                let id = ids[usize::try_from(k).unwrap()];
                tx.update(t, id, wide_row(k, round, slots)).unwrap();
            }
        }
        tx.commit().unwrap();
        e.checkpoint_flushing().unwrap();
    }
    let mut tx = e.begin();
    tx.update(t, ids[7], wide_row(7, 99, slots)).unwrap();
    tx.commit().unwrap();
    let status = e.lsm_status(t).unwrap();
    assert_eq!(status.row_runs[0], 20);
    // Reopened without a block cache (the load's point reads filled it, and the chunks the
    // scan would peek from it are outside the count).
    drop(e);
    let mut cfg = cfg;
    cfg.lsm.block_cache = false;
    let e = Engine::open(shared(&vfs), cfg).unwrap();
    let cols = [ColumnId::ZERO, ColumnId::new(7)];
    let groups = groups_per_run(&e, t);
    assert!(
        groups.iter().filter(|g| **g > 1).count() >= 15,
        "{groups:?}"
    );
    let (rows, peak, stats) = stream_peak(&e, t, &cols);
    assert_eq!(rows, 3_000);
    assert!(stats.rows_merged > 0, "{}", stats.line());
    let limit = 21 * (524_288 + 66) + 1_024 * 32 + 65_536;
    // The output chunk of 1 024 rows is handed over whole (move-through) and dropped before
    // the sample.
    let tight = chunk_bound(&e, t, &cols, PER_CHUNK) + SCAN_STATE;
    println!(
        "deep sources: scan held {peak} bytes at most, from the chunks {tight}, limit {limit}"
    );
    assert!(peak <= limit, "scan peak {peak} above {limit}");
    assert!(
        peak <= tight,
        "scan peak {peak} above the chunks' bound {tight}"
    );
}

/// A narrow row: key `k`, small values (one byte or so a slot) that change with `round`.
fn narrow_row(k: i64, round: i64, slots: usize) -> Row {
    Row::new(
        (0..slots)
            .map(|c| {
                if c == 0 {
                    Value::Int64(k)
                } else {
                    Value::Int64((k * 7 + round * 3 + c as i64) % 200)
                }
            })
            .collect(),
    )
}

/// R3-M3, item A6b (`scan_memory_is_bounded`, the long last sequence): one source of
/// `group_bytes` 64 KiB and 8 narrow slots whose group ends with a sequence of 4 000 versions
/// (kept by a pinned snapshot), so the group closes only after it: the scan holds the group's
/// needed chunks, within `65 536 + 66 + L + 32 768 + 65 536` bytes, `L` the last sequence's
/// encoded bytes as `GroupBuilder::last_sequence_bytes` reports them for the same entries.
#[test]
fn slow_scan_memory_is_bounded_with_a_long_last_sequence() {
    let slots = 8;
    let mut lsm = LsmConfig::standard();
    lsm.group_entries = [1 << 16, 1 << 16];
    lsm.group_bytes = [64 << 10, 64 << 10];
    lsm.l0_trigger = 1_000;
    lsm.l0_stop = 1_000;
    lsm.max_frozen = 1_000;
    lsm = lsm.with_memtable_bytes(256 << 20);
    lsm.block_cache = false;
    let cfg = EngineConfig {
        // Batches smaller than a chunk, so batches are returned while the group is loaded.
        stream_batch_rows: 64,
        test: TestHooks {
            work_batch: 256,
            ..TestHooks::default()
        },
        ..config(RowStorage::Column, lsm)
    };
    let vfs = SimVfs::new(6);
    let e = Engine::create(shared(&vfs), cfg.clone()).unwrap();
    let (t, _) = e.create_table(table(slots)).unwrap();
    // 15 000 rows: two groups close at the 64 KiB target, and the third (about 3 400 rows,
    // below its target) ends with the hot row's versions (review of A6b, 1: several groups).
    let n: i64 = 15_000;
    let versions = 4_000;
    let mut tx = e.begin();
    let ids: Vec<_> = (0..n)
        .map(|k| tx.insert(t, narrow_row(k, 0, slots)).unwrap())
        .collect();
    tx.commit().unwrap();
    // A pinned snapshot keeps every version of the hot (last) row.
    let pin = e.begin_read_only();
    let hot = n - 1;
    for round in 1..versions {
        let mut tx = e.begin();
        let id = ids[usize::try_from(hot).unwrap()];
        tx.update(t, id, narrow_row(hot, round, slots)).unwrap();
        tx.commit().unwrap();
    }
    e.checkpoint_flushing().unwrap();
    drop(pin);
    let status = e.lsm_status(t).unwrap();
    assert_eq!(status.row_runs[0], 1, "{status:?}");
    // `L` for the same entries: the rows, then the hot row's versions, newest first.
    let specs: Arc<[ColumnSpec]> = (0..slots)
        .map(|c| ColumnSpec {
            data_type: DataType::Int64,
            nullable: c > 0,
        })
        .collect();
    let mut b = GroupBuilder::new(specs);
    let ts0 = 10_000;
    // The hot row's group: the rows after the last full group's.
    let last_group_first = {
        let runs = e.lsm_row_runs(t).unwrap();
        let groups = runs[0].groups().unwrap();
        let g = groups.last().unwrap().clone();
        assert_eq!(groups.len(), 3, "{:?}", groups_per_run(&e, t));
        assert!(g.entries > 4_000, "{g:?}");
        i64::from(g.entries) - versions
    };
    for k in hot - last_group_first..hot {
        let r = narrow_row(k, 0, slots);
        b.push(k as u64, Timestamp::new(ts0), Some(&r)).unwrap();
    }
    let before = b.estimate();
    for round in (0..versions).rev() {
        let at = Timestamp::new(ts0 + u64::try_from(round).unwrap());
        let r = narrow_row(hot, round, slots);
        b.push(hot as u64, at, Some(&r)).unwrap();
    }
    let l = b.last_sequence_bytes();
    assert!(
        before < 64 << 10,
        "below the target before the hot row: {before}"
    );
    let cols = [ColumnId::ZERO, ColumnId::new(7)];
    let (rows, peak, stats) = stream_peak(&e, t, &cols);
    assert_eq!(rows, 15_000);
    assert_eq!(stats.groups_loaded, 3, "the last group past its target");
    let limit = 65_536 + 66 + i64::try_from(l).unwrap() + 32_768 + 65_536;
    let tight = chunk_bound(&e, t, &cols, PER_CHUNK) + SCAN_STATE;
    println!(
        "long last sequence: L = {l}, scan held {peak} bytes at most, from the chunks {tight}, \
         limit {limit}"
    );
    assert!(l > 30_000 && l < 60_000, "L {l}");
    assert!(peak <= limit, "scan peak {peak} above {limit}");
    assert!(
        peak <= tight,
        "scan peak {peak} above the chunks' bound {tight}"
    );
}

/// R3-H1, R4-M5 (item A6b; fails before: every row went the per-row way): a stream over
/// replayed chunks of a table's committed rows equals the overlay read through the per-row
/// path (`txn.rows`), and `stream_rows_bulk + stream_rows_moved` is exactly the rows of the
/// chunks with no own write in their id range (the next unmerged own write above their
/// `examined_through`), the others' rows going row by row.
#[test]
fn bulk_append_equals_per_row_pull() {
    let slots = 3;
    let cfg = EngineConfig {
        stream_batch_rows: 16,
        ..config(RowStorage::Column, LsmConfig::tiny())
    };
    let e = Engine::create(Arc::new(SimVfs::new(9)), cfg).unwrap();
    let (t, _) = e.create_table(table(slots)).unwrap();
    // 100 rows; slot 2 NULL every third row.
    let mut tx = e.begin();
    for k in 0..100 {
        let mut values = row(k, slots).values().to_vec();
        if k % 3 == 0 {
            values[2] = Value::Null;
        }
        let _ = tx.insert(t, Row::new(values)).unwrap();
    }
    tx.commit().unwrap();
    e.checkpoint_flushing().unwrap();
    let committed = {
        let tx = e.begin_read_only();
        let mut all = Vec::new();
        for b in tx.rows(t).unwrap() {
            all.extend(b.unwrap().rows());
        }
        all
    };
    assert_eq!(committed.len(), 100);
    let id = |i: usize| committed[i].0;
    let cols: Vec<ColumnId> = (0..slots)
        .map(|c| ColumnId::new(u16::try_from(c).unwrap()))
        .collect();
    let types = vec![DataType::Int64; slots];

    /// One chunk: committed rows `rows` (indices), `examined_through` the row index given (or
    /// the last row's), `None` for an empty chunk at its predecessor's point.
    struct Chunk {
        rows: Vec<usize>,
        through: Option<usize>,
    }
    let span = |r: std::ops::Range<usize>| Chunk {
        rows: r.collect(),
        through: None,
    };
    enum Own {
        Update(usize),
        Delete(usize),
        Insert,
    }
    struct Case {
        what: &'static str,
        own: Vec<Own>,
        chunks: Vec<Chunk>,
        /// `(moved, bulk)` when the case pins them.
        pinned: Option<(u64, u64)>,
    }
    let without = |r: std::ops::Range<usize>, skip: usize| Chunk {
        rows: r.filter(|i| *i != skip).collect(),
        through: None,
    };
    let cases = vec![
        Case {
            what: "an own write at a chunk's last id",
            own: vec![Own::Update(19)],
            // The first chunk per row leaves 4 rows in `current`: they are a batch of their
            // own and the next chunks move through.
            chunks: vec![span(0..20), span(20..60), span(60..100)],
            pinned: Some((80, 0)),
        },
        Case {
            what: "an own write in (last id, examined_through]",
            own: vec![Own::Update(20)],
            chunks: vec![
                Chunk {
                    rows: (0..20).collect(),
                    through: Some(20),
                },
                span(21..100),
            ],
            pinned: Some((79, 0)),
        },
        Case {
            what: "an own delete in range",
            own: vec![Own::Delete(25)],
            chunks: vec![span(0..20), span(20..40), span(40..100)],
            pinned: None,
        },
        Case {
            what: "an own write below the chunk's first id, not merged",
            own: vec![Own::Update(40)],
            // Moved (as batches of 16, 16 and 8), per row (a batch of its own), moved.
            chunks: vec![span(0..40), without(40..70, 40), span(70..100)],
            pinned: Some((70, 0)),
        },
        Case {
            what: "a partly full current pushed past stream_batch_rows",
            own: vec![Own::Update(3)],
            // Chunks below the move-through size are appended one by one, over a batch's end.
            chunks: std::iter::once(span(0..5))
                .chain((5..30).map(|i| span(i..i + 1)))
                .chain(std::iter::once(span(30..100)))
                .collect(),
            pinned: Some((70, 25)),
        },
        Case {
            what: "an empty chunk, a chunk below the move-through size, and an own insert",
            own: vec![Own::Insert],
            chunks: vec![
                span(0..1),
                Chunk {
                    rows: Vec::new(),
                    through: Some(0),
                },
                span(1..16),
                span(16..100),
            ],
            // One row below the move-through size (2) is appended; the 15 and the 84 rows
            // move through, the one row a batch of its own.
            pinned: Some((99, 1)),
        },
        Case {
            what: "a chunk of exactly the move-through size (2 rows) into an empty batch",
            own: Vec::new(),
            chunks: vec![span(0..2), span(2..100)],
            pinned: Some((100, 0)),
        },
        Case {
            what: "an own insert inside the last chunk's examined range",
            own: vec![Own::Insert],
            chunks: vec![
                span(0..50),
                Chunk {
                    rows: (50..100).collect(),
                    through: Some(usize::MAX),
                },
            ],
            pinned: Some((50, 0)),
        },
    ];
    for case in cases {
        let mut tx = e.begin();
        let mut own_ids = Vec::new();
        for w in &case.own {
            match w {
                Own::Update(i) => {
                    let mut values = committed[*i].1.clone();
                    values[1] = Value::Int64(-1);
                    tx.update(t, id(*i), Row::new(values)).unwrap();
                    own_ids.push(id(*i));
                }
                Own::Delete(i) => {
                    tx.delete(t, id(*i)).unwrap();
                    own_ids.push(id(*i));
                }
                Own::Insert => own_ids.push(tx.insert(t, row(1_000, slots)).unwrap()),
            }
        }
        own_ids.sort();
        // The chunks as batches, each with its `examined_through`.
        let mut replay = Vec::new();
        let mut prev = None;
        let (mut fast, mut per_row) = (0u64, 0u64);
        for c in &case.chunks {
            let rows: Vec<_> = c.rows.iter().map(|i| committed[*i].clone()).collect();
            let through = match c.through {
                Some(usize::MAX) => Some(rizzdb_core::RowId::new(1 << 40)),
                Some(i) => Some(id(i)),
                None => rows.last().map(|r| r.0).or(prev),
            };
            // No own write in range: the next own write above `prev` is above `through`.
            let next = own_ids.iter().find(|w| prev.is_none_or(|p| **w > p));
            let clean = next.is_none_or(|w| through.is_some_and(|t| *w > t));
            let n = rows.len() as u64;
            if clean {
                fast += n;
            } else {
                per_row += rows.iter().filter(|r| !own_ids.contains(&r.0)).count() as u64;
            }
            replay.push((rizzdb_core::Batch::from_rows(&types, rows), through));
            prev = through.or(prev);
        }
        let mut want = Vec::new();
        for b in tx.rows(t).unwrap() {
            want.extend(b.unwrap().rows());
        }
        let (got, s) = capture_scan_stats(|| {
            let stream = rizzdb_txn::BatchStream::replay_through(&tx, t, &cols, replay).unwrap();
            let mut got = Vec::new();
            let mut sizes = Vec::new();
            for b in stream {
                let b = b.unwrap();
                sizes.push(b.len());
                got.extend(b.rows());
            }
            assert!(sizes.iter().all(|n| *n <= 16), "{}: {sizes:?}", case.what);
            let (last, full) = sizes.split_last().unwrap();
            assert!(full.iter().all(|n| *n > 0) && (*last > 0 || full.is_empty()));
            got
        });
        assert_eq!(got, want, "{}", case.what);
        assert_eq!(
            (
                s.stream_rows_moved + s.stream_rows_bulk,
                s.stream_rows_per_row
            ),
            (fast, per_row),
            "{}",
            case.what
        );
        if let Some(p) = case.pinned {
            assert_eq!(
                (s.stream_rows_moved, s.stream_rows_bulk),
                p,
                "{}",
                case.what
            );
        }
        tx.abort();
    }
}

/// A scan hints the chunks of its next groups to the file system before it reads them
/// (`RunHandle::will_need`, `file_hints`): without a filter about one hint per chunk it reads
/// later (the first group's are read at once), never a chunk it does not read; with a filter,
/// not the chunks of the groups its zones skip.
#[test]
fn a_scan_hints_the_chunks_of_its_next_groups() {
    let (e, r, t) = engines_reading(4);
    insert([&e, &r], t, 0..200, 4);
    e.checkpoint_flushing().unwrap();
    e.lsm_compact_all(t).unwrap();
    let cols = [ColumnId::ZERO, ColumnId::new(1), ColumnId::new(3)];
    // Keys below 50 (`c1 = 10 k + 1`): the later groups' zones exclude them, within the
    // window hinted from the last loaded group.
    let filter = ValueRange {
        column: ColumnId::new(1),
        lower: Bound::Unbounded,
        upper: Bound::Excluded(Value::Int64(501)),
    };
    for f in [None, Some(&filter)] {
        let read = |engine: &Engine| {
            engine
                .begin_read_only()
                .scan_table_columns(t, &cols, f.map_or(&[][..], std::slice::from_ref))
                .unwrap()
                .rows()
        };
        let ((got, s), profile) = rizzdb_core::profile::capture(|| capture_scan_stats(|| read(&e)));
        assert_eq!(got, read(&r), "filter {f:?}");
        let hints = profile.counter(rizzdb_core::profile::Counter::FileHints);
        assert!(
            hints <= s.chunks_read,
            "filter {f:?}: {hints} hints, {}",
            s.line()
        );
        assert!(
            hints * 4 >= s.chunks_read * 3,
            "filter {f:?}: {hints} hints, {}",
            s.line()
        );
        if f.is_some() {
            assert!(s.groups_skipped > 0, "{}", s.line());
        }
    }
}

/// A fetch of rows by id across many groups hints the groups ahead of the one it reads
/// (`FetchAhead`, `file_hints`), never more ranges than it then reads, with the scan's values.
#[test]
fn a_fetch_hints_the_groups_of_its_next_rows() {
    let (e, _r, t) = engines_reading(4);
    insert([&e, &_r], t, 0..200, 4);
    e.checkpoint_flushing().unwrap();
    e.lsm_compact_all(t).unwrap();
    let cols = [ColumnId::new(1)];
    let all = e
        .begin_read_only()
        .scan_table_columns(t, &cols, &[])
        .unwrap();
    let ids: Vec<rizzdb_core::RowId> = all.row_ids.iter().copied().step_by(5).collect();
    let (batch, profile) = rizzdb_core::profile::capture(|| {
        e.begin_read_only()
            .fetch_rows_columns(t, &ids, &cols)
            .unwrap()
    });
    assert_eq!(batch.row_ids, ids);
    for (n, id) in ids.iter().enumerate() {
        let at = all.row_ids.iter().position(|x| x == id).unwrap();
        assert_eq!(batch.columns[0].get(n), all.columns[0].get(at));
    }
    let hints = profile.counter(rizzdb_core::profile::Counter::FileHints);
    let reads = profile.counter(rizzdb_core::profile::Counter::FileReads);
    assert!(
        hints > 0 && hints <= reads,
        "{hints} hints, {reads} file reads"
    );
}

/// Rows read by a list of primary keys (`Txn::get_many_by_pk_projected`) are the rows the
/// keys read one by one, in the keys' order: absent and repeated keys, a projection
/// in another order, and a transaction's own writes. Without own writes the rows
/// are read as one batch, which hints its reads.
#[test]
fn rows_by_many_keys_are_the_rows_key_by_key() {
    let (e, r, t) = engines(6);
    insert([&e, &r], t, 0..200, 6);
    e.checkpoint_flushing().unwrap();
    e.lsm_compact_all(t).unwrap();
    let cols = [ColumnId::new(4), ColumnId::new(1)];
    let keys: Vec<Value> = [1500, 30, 9990, 770, 30, 1990, -5, 0]
        .into_iter()
        .map(Value::Int64)
        .collect();
    let one_by_one = |tx: &rizzdb_txn::Txn<'_>| -> Vec<Option<(rizzdb_core::RowId, Vec<Value>)>> {
        keys.iter()
            .map(|k| {
                tx.get_by_pk_projected(t, std::slice::from_ref(k), &cols)
                    .unwrap()
            })
            .collect()
    };
    let want = one_by_one(&r.begin_read_only());
    assert_eq!(want.iter().flatten().count(), 6);
    let (got, profile) = rizzdb_core::profile::capture(|| {
        e.begin_read_only()
            .get_many_by_pk_projected(t, &keys, &cols)
            .unwrap()
    });
    assert_eq!(got, want);
    let hints = profile.counter(rizzdb_core::profile::Counter::FileHints);
    assert!(hints > 0, "{hints} hints");

    // Own writes: an update, a delete and an insert among the keys.
    for engine in [&e, &r] {
        let mut tx = engine.begin();
        let (id, _) = tx.get_by_pk(t, &[Value::Int64(770)]).unwrap().unwrap();
        let mut values: Vec<Value> = (0..6).map(|c| Value::Int64(770 + c)).collect();
        values[4] = Value::Int64(-1);
        tx.update(t, id, Row::new(values)).unwrap();
        let (id, _) = tx.get_by_pk(t, &[Value::Int64(30)]).unwrap().unwrap();
        tx.delete(t, id).unwrap();
        let _ = tx.insert(t, row(999, 6)).unwrap();
        let got = tx.get_many_by_pk_projected(t, &keys, &cols).unwrap();
        assert_eq!(got, one_by_one(&tx));
        assert_eq!(got[3].as_ref().unwrap().1[0], Value::Int64(-1));
        assert!(got[1].is_none() && got[2].is_some());
    }

    // A key of another type is refused as for one key.
    let bad = [Value::Int64(1), Value::Text("x".into())];
    assert!(
        e.begin_read_only()
            .get_many_by_pk_projected(t, &bad, &cols)
            .is_err()
    );
}

/// `Txn::get_many_by_pk_batch` returns deduplicated present rows in ascending `RowId` order
/// across misses, duplicate keys, `RowCache` hits, own writes, and both row and column storage.
#[test]
fn get_many_by_pk_batch_matches_key_by_key() {
    for storage in [RowStorage::Column, RowStorage::Lsm] {
        let mut lsm = LsmConfig::tiny();
        lsm.group_entries = [16, 16];
        let e = Engine::create(Arc::new(SimVfs::new(41)), config(storage, lsm)).unwrap();
        let (t, _) = e.create_table(table(6)).unwrap();
        let mut tx = e.begin();
        for i in 0..200 {
            tx.insert(t, row(i, 6)).unwrap();
        }
        tx.commit().unwrap();
        e.checkpoint_flushing().unwrap();
        e.lsm_compact_all(t).unwrap();

        let cols = [ColumnId::new(4), ColumnId::new(1)];
        // Prime one key in RowCache so the batch mixes RowCache hits and misses.
        assert!(
            e.begin_read_only()
                .get_by_pk(t, &[Value::Int64(30)])
                .unwrap()
                .is_some()
        );
        let keys: Vec<Value> = [1500, 30, 9990, 770, 30, 1990, -5, 0]
            .into_iter()
            .map(Value::Int64)
            .collect();
        let batch = e
            .begin_read_only()
            .get_many_by_pk_batch(t, &keys, &cols)
            .unwrap();
        let mut want: Vec<(rizzdb_core::RowId, Vec<Value>)> = e
            .begin_read_only()
            .get_many_by_pk_projected(t, &keys, &cols)
            .unwrap()
            .into_iter()
            .flatten()
            .collect();
        want.sort_by_key(|(id, _)| *id);
        want.dedup_by_key(|(id, _)| *id);
        assert_eq!(batch.row_ids.len(), want.len());
        assert_eq!(batch.row_ids.len(), 5);
        for (i, (id, vals)) in want.iter().enumerate() {
            assert_eq!(batch.row_ids[i], *id);
            assert_eq!(batch.columns[0].get(i), vals[0]);
            assert_eq!(batch.columns[1].get(i), vals[1]);
        }

        // All-miss batch returns empty columns of the right types.
        let misses = [Value::Int64(-1), Value::Int64(-2)];
        let empty = e
            .begin_read_only()
            .get_many_by_pk_batch(t, &misses, &cols)
            .unwrap();
        assert!(empty.row_ids.is_empty());
        assert_eq!(empty.columns.len(), 2);

        // Own writes overlay: update, delete, insert.
        let mut tx = e.begin();
        let (id77, _) = tx.get_by_pk(t, &[Value::Int64(770)]).unwrap().unwrap();
        let mut vals: Vec<Value> = (0..6).map(|c| Value::Int64(770 + c)).collect();
        vals[4] = Value::Int64(-42);
        tx.update(t, id77, Row::new(vals)).unwrap();
        let (id3, _) = tx.get_by_pk(t, &[Value::Int64(30)]).unwrap().unwrap();
        tx.delete(t, id3).unwrap();
        tx.insert(t, row(999, 6)).unwrap();
        let overlaid = tx.get_many_by_pk_batch(t, &keys, &cols).unwrap();
        assert_eq!(overlaid.row_ids.len(), 5);
        let pos77 = overlaid.row_ids.binary_search(&id77).unwrap();
        assert_eq!(overlaid.columns[0].get(pos77), Value::Int64(-42));
        assert!(overlaid.row_ids.binary_search(&id3).is_err());

        // Invalid column id fails even when all keys miss.
        assert!(
            e.begin_read_only()
                .get_many_by_pk_batch(t, &misses, &[ColumnId::new(99)])
                .is_err()
        );
    }
}

fn bound(b: &Bound<Vec<Value>>) -> Bound<&[Value]> {
    match b {
        Bound::Included(v) => Bound::Included(&v[..]),
        Bound::Excluded(v) => Bound::Excluded(&v[..]),
        Bound::Unbounded => Bound::Unbounded,
    }
}

/// A key range of a column-primary table read as columns (`Txn::scan_range_batch`) is the
/// rows of `Txn::scan_range` in their order, projected: over rows inserted in key order and
/// against it (owners that do not ascend with the keys), updated and deleted rows, runs and
/// a memtable, at chunks of 1, 7 and 1 000 keys; a transaction with writes to the table
/// reads rows.
#[test]
fn a_key_range_as_columns_is_its_rows() {
    for work_batch in [1, 7, 1_000] {
        let (e, r, t) = engines_with(6, work_batch);
        insert([&e, &r], t, 0..300, 6);
        e.checkpoint_flushing().unwrap();
        e.lsm_compact_all(t).unwrap();
        for engine in [&e, &r] {
            // Keys against the order of their row ids.
            let mut tx = engine.begin();
            for k in (300..500).rev() {
                let _ = tx.insert(t, row(k, 6)).unwrap();
            }
            tx.commit().unwrap();
            let mut tx = engine.begin();
            for k in (0..500).step_by(7) {
                let (id, _) = tx.get_by_pk(t, &[Value::Int64(k * 10)]).unwrap().unwrap();
                if k % 3 == 0 {
                    tx.delete(t, id).unwrap();
                } else {
                    let mut values: Vec<Value> = (0..6).map(|c| Value::Int64(k * 10 + c)).collect();
                    values[4] = Value::Int64(-k);
                    tx.update(t, id, Row::new(values)).unwrap();
                }
            }
            tx.commit().unwrap();
        }
        e.checkpoint_flushing().unwrap();
        // A memtable on top.
        insert([&e, &r], t, 500..520, 6);
        let tx = e.begin_read_only();
        let reference = r.begin_read_only();
        let def = tx.table_def(t).unwrap();
        let key = |k: i64| vec![Value::Int64(k * 10)];
        let ranges = [
            (Bound::Unbounded, Bound::Unbounded),
            (Bound::Included(key(10)), Bound::Excluded(key(40))),
            (Bound::Excluded(key(250)), Bound::Included(key(420))),
            (Bound::Included(key(490)), Bound::Unbounded),
            (Bound::Included(key(600)), Bound::Unbounded),
        ];
        let projections: [&[ColumnId]; 3] = [
            &[],
            &[ColumnId::new(4), ColumnId::new(1)],
            &[ColumnId::ZERO],
        ];
        for (lower, upper) in &ranges {
            let range =
                rizzdb_core::KeyRange::from_values(&def, bound(lower), bound(upper)).unwrap();
            let rows = tx.scan_range(t, &range).unwrap();
            let want: Vec<Row> = reference
                .scan_range(t, &range)
                .unwrap()
                .into_iter()
                .map(|(_, row)| row)
                .collect();
            assert_eq!(
                rows.iter().map(|(_, row)| row.clone()).collect::<Vec<_>>(),
                want,
                "work batch {work_batch}, {range:?}"
            );
            for cols in projections {
                let batch = tx.scan_range_batch(t, &range, cols).unwrap().unwrap();
                assert_eq!(
                    batch.row_ids,
                    rows.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
                    "work batch {work_batch}, {range:?}, {cols:?}"
                );
                for (col, c) in batch.columns.iter().zip(cols) {
                    let got: Vec<Value> = (0..col.len()).map(|i| col.get(i)).collect();
                    let want: Vec<Value> = rows
                        .iter()
                        .map(|(_, row)| row.slot(&def, *c).clone())
                        .collect();
                    assert_eq!(got, want, "work batch {work_batch}, {range:?}, {c:?}");
                }
            }
        }
        // Own writes are an overlay on rows.
        let mut tx = e.begin();
        let _ = tx.insert(t, row(900, 6)).unwrap();
        assert!(
            tx.scan_range_batch(t, &rizzdb_core::KeyRange::all(), &[ColumnId::ZERO])
                .unwrap()
                .is_none()
        );
    }
}

/// A scan of several columns reads a group's chunks the cache does not hold together (one
/// file read for chunks that lie together, `RunHandle::scan_chunks`), with the reference's
/// rows, with and without a filter.
#[test]
fn a_group_s_chunks_are_read_together() {
    let (e, r, t) = engines(4);
    insert([&e, &r], t, 0..200, 4);
    e.checkpoint_flushing().unwrap();
    e.lsm_compact_all(t).unwrap();
    let cols = [ColumnId::ZERO, ColumnId::new(1), ColumnId::new(3)];
    let filter = ValueRange {
        column: ColumnId::new(3),
        lower: Bound::Included(Value::Int64(503)),
        upper: Bound::Excluded(Value::Int64(1_503)),
    };
    for f in [None, Some(&filter)] {
        let read = |engine: &Engine| {
            engine
                .begin_read_only()
                .scan_table_columns(t, &cols, f.map_or(&[][..], std::slice::from_ref))
                .unwrap()
                .rows()
        };
        let ((got, s), profile) = rizzdb_core::profile::capture(|| capture_scan_stats(|| read(&e)));
        assert_eq!(got, read(&r), "filter {f:?}");
        let reads = profile.counter(rizzdb_core::profile::Counter::FileReads);
        assert!(s.chunks_read > 0, "{}", s.line());
        // One read of a loaded group's chunks, and one other read per group (without:
        // a read a chunk, 52 reads for 13 groups' 39 chunks).
        assert!(
            reads <= s.groups_loaded + s.groups_total,
            "filter {f:?}: {reads} file reads for {} chunks of {} groups ({} loaded)",
            s.chunks_read,
            s.groups_total,
            s.groups_loaded
        );
    }
}

/// Cold scan of few columns over a multi-group clustered column run coalesces each column's
/// chunks across consecutive groups of a cluster into one bounded file read; warm re-scans hit
/// the block cache with zero file reads; selective zone-skipping scans read only non-excluded
/// groups.
#[test]
fn a_cluster_s_column_chunks_are_read_together() {
    let mut lsm = LsmConfig::tiny();
    lsm.group_entries = [32, 32];
    lsm.cluster_bytes = 256 << 10; // pack ~32 groups into one multi-group cluster
    let vfs = SimVfs::new(83);
    let cfg = config(RowStorage::Column, lsm);
    let e = Engine::create(shared(&vfs), cfg.clone()).unwrap();
    let r = Engine::create(
        Arc::new(SimVfs::new(84)),
        config(RowStorage::Reference, LsmConfig::default()),
    )
    .unwrap();
    let (t, _) = e.create_table(table(8)).unwrap();
    r.create_table(table(8)).unwrap();
    insert([&e, &r], t, 0..1024, 8);
    e.checkpoint_flushing().unwrap();
    e.lsm_compact_all(t).unwrap();
    drop(e);

    // Cold reopen: empty block cache.
    let e = Engine::open(shared(&vfs), cfg).unwrap();
    let runs = e.lsm_row_runs(t).unwrap();
    assert_eq!(runs.len(), 1);
    let dir = runs[0].groups().unwrap();
    let n_groups = dir.len();
    assert!(n_groups >= 20, "expected >= 20 groups, got {n_groups}");
    let cluster = dir.cluster_bounds(0).expect("expected multi-group cluster");
    assert!(
        cluster.len() >= 10,
        "expected >= 10 groups in first cluster, got {cluster:?}"
    );
    let mut n_clusters = 0usize;
    let mut g = 0;
    while g < n_groups {
        g = dir.cluster_bounds(g).map_or(g + 1, |c| c.end);
        n_clusters += 1;
    }

    let cols = [ColumnId::ZERO, ColumnId::new(3)];
    let read = |engine: &Engine, f: Option<&ValueRange>| {
        engine
            .begin_read_only()
            .scan_table_columns(t, &cols, f.map_or(&[][..], std::slice::from_ref))
            .unwrap()
            .rows()
    };

    // 1. Cold unfiltered scan of 2 columns across 32 groups: ~1 read per column per cluster
    // In debug builds, each loaded dense group runs an unaccounted sequence cross-check read
    // and each zone-skipped group runs an unaccounted filter-column cross-check read.
    let debug_extra = |s: &rizzdb_txn::ScanStats| -> u64 {
        if cfg!(debug_assertions) {
            s.groups_loaded + s.groups_skipped
        } else {
            0
        }
    };
    let ((got, s_cold), p_cold) =
        rizzdb_core::profile::capture(|| capture_scan_stats(|| read(&e, None)));
    assert_eq!(got, read(&r, None));
    let cold_reads = p_cold.counter(rizzdb_core::profile::Counter::FileReads);
    assert!(
        s_cold.chunks_read >= (n_groups * cols.len()) as u64,
        "expected >= {} chunks_read, got {}",
        n_groups * cols.len(),
        s_cold.chunks_read
    );
    let cold_data_reads = cold_reads.saturating_sub(debug_extra(&s_cold));
    assert!(
        cold_data_reads <= (n_clusters * cols.len()) as u64,
        "cold scan did {cold_data_reads} data file reads ({cold_reads} total) for {} chunks across {n_groups} groups in {n_clusters} cluster(s)",
        s_cold.chunks_read
    );

    // 2. Warm re-scan hits the block cache with zero data file reads and exact same rows.
    let ((got_warm, s_warm), p_warm) =
        rizzdb_core::profile::capture(|| capture_scan_stats(|| read(&e, None)));
    assert_eq!(got_warm, got);
    assert_eq!(
        p_warm
            .counter(rizzdb_core::profile::Counter::FileReads)
            .saturating_sub(debug_extra(&s_warm)),
        0,
        "warm re-scan should hit cache with 0 data file reads"
    );

    // 3. Cold selective scan that skips most groups via zone maps (reopen to clear cache).
    drop(e);
    let mut lsm_nocache = lsm;
    lsm_nocache.scan_chunks = false;
    let e = Engine::open(shared(&vfs), config(RowStorage::Column, lsm_nocache)).unwrap();
    let filter = ValueRange {
        column: ColumnId::new(3),
        lower: Bound::Included(Value::Int64(2_000)),
        upper: Bound::Excluded(Value::Int64(4_000)),
    };
    let ((got_sel, s_sel), p_sel) =
        rizzdb_core::profile::capture(|| capture_scan_stats(|| read(&e, Some(&filter))));
    assert_eq!(got_sel, read(&r, Some(&filter)));
    assert!(s_sel.groups_skipped > 0, "expected zone-skipped groups");
    // Subtract debug cross-check reads and the 2 cold metadata reads (block index + group
    // directory loaded on first access after reopen; ADR-0014 evictable run metadata).
    let sel_data_reads = p_sel
        .counter(rizzdb_core::profile::Counter::FileReads)
        .saturating_sub(debug_extra(&s_sel))
        .saturating_sub(2);
    assert!(
        sel_data_reads <= (n_clusters * cols.len()) as u64,
        "selective cold scan did {sel_data_reads} data file reads for {} loaded groups ({} skipped)",
        s_sel.groups_loaded,
        s_sel.groups_skipped
    );
}

/// Latency-injected `Vfs` wrapper that optionally executes `read_many` across scoped threads,
/// verifying batched cold lookups achieve parallel speedup, return identical rows, record
/// exact read/byte counters, and surface `Io` errors cleanly.
#[test]
#[allow(clippy::disallowed_methods)]
fn slow_parallel_read_many_speeds_up_batched_cold_lookups_and_propagates_errors() {
    use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    use rizzdb_core::profile::{Counter, capture};
    use rizzdb_core::{Error, Result};
    use rizzdb_log::{VfsFile, VfsLock, VfsReadFile};

    const DELAY: Duration = Duration::from_millis(8);

    struct LatencyVfs {
        inner: Arc<dyn Vfs>,
        parallel: bool,
        fail_reads: Arc<AtomicBool>,
        max_inflight: Arc<AtomicUsize>,
        inflight: Arc<AtomicUsize>,
        read_many_calls: Arc<AtomicU64>,
    }

    struct LatencyReadFile {
        inner: Arc<dyn VfsReadFile>,
        name: String,
        parallel: bool,
        fail_reads: Arc<AtomicBool>,
        max_inflight: Arc<AtomicUsize>,
        inflight: Arc<AtomicUsize>,
        read_many_calls: Arc<AtomicU64>,
    }

    impl LatencyReadFile {
        fn read_one(&self, offset: u64, len: usize) -> Result<Vec<u8>> {
            let cur = self.inflight.fetch_add(1, Ordering::AcqRel) + 1;
            self.max_inflight.fetch_max(cur, Ordering::AcqRel);
            std::thread::sleep(DELAY);
            let res = if self.fail_reads.load(Ordering::Acquire) {
                Err(Error::io(
                    "read_at",
                    self.name.clone(),
                    "injected read failure".to_owned(),
                ))
            } else {
                self.inner.read_at(offset, len)
            };
            self.inflight.fetch_sub(1, Ordering::AcqRel);
            res
        }
    }

    impl VfsReadFile for LatencyReadFile {
        fn len(&self) -> Result<u64> {
            self.inner.len()
        }

        fn read_at(&self, offset: u64, len: usize) -> Result<Vec<u8>> {
            self.read_one(offset, len)
        }

        fn read_into(&self, offset: u64, buf: &mut [u8]) -> Result<usize> {
            let bytes = self.read_one(offset, buf.len())?;
            buf[..bytes.len()].copy_from_slice(&bytes);
            Ok(bytes.len())
        }

        fn supports_parallel_reads(&self) -> bool {
            self.parallel
        }

        fn read_many(&self, ranges: &[(u64, usize)]) -> Result<Vec<Vec<u8>>> {
            self.read_many_calls.fetch_add(1, Ordering::Relaxed);
            if !self.parallel || ranges.len() < 2 {
                let mut out = Vec::with_capacity(ranges.len());
                for &(off, len) in ranges {
                    out.push(self.read_one(off, len)?);
                }
                return Ok(out);
            }
            std::thread::scope(|s| {
                let handles: Vec<_> = ranges
                    .iter()
                    .map(|&(off, len)| s.spawn(move || self.read_one(off, len)))
                    .collect();
                handles
                    .into_iter()
                    .map(|h| h.join().expect("reader thread"))
                    .collect()
            })
        }

        fn read_many_files(
            &self,
            requests: &[(Arc<dyn VfsReadFile>, u64, usize)],
        ) -> Result<Vec<Vec<u8>>> {
            self.read_many_calls.fetch_add(1, Ordering::Relaxed);
            if !self.parallel || requests.len() < 2 {
                let mut out = Vec::with_capacity(requests.len());
                for (file, off, len) in requests {
                    out.push(file.read_at(*off, *len)?);
                }
                return Ok(out);
            }
            std::thread::scope(|s| {
                let handles: Vec<_> = requests
                    .iter()
                    .map(|(file, off, len)| {
                        let file = Arc::clone(file);
                        let (off, len) = (*off, *len);
                        s.spawn(move || file.read_at(off, len))
                    })
                    .collect();
                handles
                    .into_iter()
                    .map(|h| h.join().expect("reader thread"))
                    .collect()
            })
        }

        fn supports_batch_reads(&self) -> bool {
            self.parallel
        }

        fn read_batch_unordered(
            &self,
            slots: &mut [rizzdb_log::IoReadSlot<'_>],
            on_complete: &mut rizzdb_log::IoBatchComplete<'_>,
        ) -> Result<rizzdb_log::IoBatchSummary> {
            self.read_many_calls.fetch_add(1, Ordering::Relaxed);
            if !self.parallel || slots.len() < 2 {
                return rizzdb_log::execute_sequential_batch(slots, on_complete);
            }
            let results: Vec<Result<usize>> = std::thread::scope(|s| {
                let handles: Vec<_> = slots
                    .iter_mut()
                    .map(|slot| {
                        let file = slot.file;
                        let offset = slot.offset;
                        let buf: &mut [u8] = slot.buf;
                        s.spawn(move || file.read_into(offset, buf))
                    })
                    .collect();
                handles
                    .into_iter()
                    .map(|h| h.join().expect("batch reader thread"))
                    .collect()
            });
            let mut summary = rizzdb_log::IoBatchSummary::default();
            for (idx, (slot, res)) in slots.iter().zip(results).enumerate() {
                summary.completed += 1;
                let flow = match res {
                    Ok(n) => on_complete(idx, Ok(&slot.buf[..n])),
                    Err(e) => on_complete(idx, Err(e)),
                };
                if flow.is_break() {
                    summary.cancelled = slots.len().saturating_sub(idx + 1);
                    break;
                }
            }
            Ok(summary)
        }
    }

    impl Vfs for LatencyVfs {
        fn create(&self, name: &str) -> Result<Box<dyn VfsFile>> {
            self.inner.create(name)
        }
        fn open(&self, name: &str) -> Result<Box<dyn VfsFile>> {
            self.inner.open(name)
        }
        fn create_preallocated(&self, name: &str, len: u64) -> Result<Box<dyn VfsFile>> {
            self.inner.create_preallocated(name, len)
        }
        fn open_read(&self, name: &str) -> Result<Box<dyn VfsReadFile>> {
            Ok(Box::new(LatencyReadFile {
                inner: Arc::from(self.inner.open_read(name)?),
                name: name.to_owned(),
                parallel: self.parallel,
                fail_reads: Arc::clone(&self.fail_reads),
                max_inflight: Arc::clone(&self.max_inflight),
                inflight: Arc::clone(&self.inflight),
                read_many_calls: Arc::clone(&self.read_many_calls),
            }))
        }
        fn list(&self) -> Result<Vec<String>> {
            self.inner.list()
        }
        fn list_other(&self) -> Result<Vec<String>> {
            self.inner.list_other()
        }
        fn rename(&self, from: &str, to: &str) -> Result<()> {
            self.inner.rename(from, to)
        }
        fn remove(&self, name: &str) -> Result<()> {
            self.inner.remove(name)
        }
        fn sync_dir(&self) -> Result<()> {
            self.inner.sync_dir()
        }
        fn prefers_preallocation(&self) -> bool {
            self.inner.prefers_preallocation()
        }
        fn random_u64(&self) -> u64 {
            self.inner.random_u64()
        }
        fn lock(&self) -> Result<Box<dyn VfsLock>> {
            self.inner.lock()
        }
        fn exists(&self, name: &str) -> Result<bool> {
            self.inner.exists(name)
        }
        fn export(&self, name: &str, len: u64, dest: &dyn Vfs, to: &str) -> Result<u64> {
            self.inner.export(name, len, dest, to)
        }
    }

    for (label, run_target_bytes) in [("single-run", 8 << 20), ("multi-run", 4096)] {
        for storage in [RowStorage::Column, RowStorage::Lsm] {
            let base_vfs = SimVfs::new(42);
            let lsm = LsmConfig {
                block_bytes: 512,
                run_target_bytes,
                group_entries: [16, 16],
                group_bytes: [4096, 4096],
                max_group_entries: 32,
                cluster_bytes: 256 * 1024,
                ..LsmConfig::default()
            };
            let e = Engine::create(shared(&base_vfs), config(storage, lsm)).unwrap();
            let (t, _) = e.create_table(table(6)).unwrap();
            {
                let mut tx = e.begin();
                for k in 0..320 {
                    let _ = tx.insert(t, row(k, 6)).unwrap();
                }
                tx.commit().unwrap();
            }
            e.checkpoint_flushing().unwrap();
            e.lsm_compact_all(t).unwrap();
            drop(e);

            let cols = [
                ColumnId::new(1),
                ColumnId::new(2),
                ColumnId::new(3),
                ColumnId::new(4),
                ColumnId::new(5),
            ];
            // 10 keys spread across distinct runs / groups / blocks.
            let keys: Vec<Value> = (0..10).map(|i| Value::Int64(i * 31 * 10)).collect();

            let run_case = |parallel: bool| {
                let fail_reads = Arc::new(AtomicBool::new(false));
                let max_inflight = Arc::new(AtomicUsize::new(0));
                let read_many_calls = Arc::new(AtomicU64::new(0));
                let vfs: Arc<dyn Vfs> = Arc::new(LatencyVfs {
                    inner: shared(&base_vfs),
                    parallel,
                    fail_reads: Arc::clone(&fail_reads),
                    max_inflight: Arc::clone(&max_inflight),
                    inflight: Arc::new(AtomicUsize::new(0)),
                    read_many_calls: Arc::clone(&read_many_calls),
                });
                let engine = Engine::open(vfs, config(storage, lsm)).unwrap();
                let start = Instant::now();
                let (rows, profile) = capture(|| {
                    engine
                        .begin_read_only()
                        .get_many_by_pk_batch(t, &keys, &cols)
                        .unwrap()
                });
                let elapsed = start.elapsed();
                (
                    engine,
                    fail_reads,
                    rows,
                    profile,
                    elapsed,
                    max_inflight.load(Ordering::Acquire),
                    read_many_calls.load(Ordering::Relaxed),
                )
            };

            let (e_ser, _, rows_ser, prof_ser, dur_ser, max_ser, _) = run_case(false);
            drop(e_ser);
            let (e_par, fail_par, rows_par, prof_par, dur_par, max_par, many_calls) =
                run_case(true);

            assert_eq!(
                rows_par.row_ids, rows_ser.row_ids,
                "{label}/{storage:?}: parallel vs serial row_ids mismatch"
            );
            assert_eq!(
                rows_par.columns, rows_ser.columns,
                "{label}/{storage:?}: parallel vs serial columns mismatch"
            );
            assert_eq!(rows_par.row_ids.len(), 10);
            assert!(
                many_calls > 0,
                "{label}/{storage:?}: expected read_many/read_many_files calls on parallel handle"
            );
            assert!(
                max_ser <= 1 && max_par >= 4,
                "{label}/{storage:?}: expected concurrent reads (serial max={max_ser}, parallel max={max_par})"
            );
            assert!(
                prof_par.counter(Counter::FileReads) > 0
                    && prof_par.counter(Counter::FileReadBytes) > 0,
                "{label}/{storage:?}: expected FileReads and FileReadBytes to be recorded"
            );
            assert!(
                dur_par * 3 < dur_ser * 2,
                "{label}/{storage:?}: expected >1.5x wall-clock speedup (parallel={dur_par:?}, serial={dur_ser:?}, ser_reads={}, par_reads={})",
                prof_ser.counter(Counter::FileReads),
                prof_par.counter(Counter::FileReads),
            );

            // Error propagation: open cleanly first (manifest/footer), then fail reads on query.
            drop(e_par);
            let _ = fail_par;
            let fail_flag = Arc::new(AtomicBool::new(false));
            let vfs_err: Arc<dyn Vfs> = Arc::new(LatencyVfs {
                inner: shared(&base_vfs),
                parallel: true,
                fail_reads: Arc::clone(&fail_flag),
                max_inflight: Arc::new(AtomicUsize::new(0)),
                inflight: Arc::new(AtomicUsize::new(0)),
                read_many_calls: Arc::new(AtomicU64::new(0)),
            });
            let engine_err = Engine::open(vfs_err, config(storage, lsm)).unwrap();
            fail_flag.store(true, Ordering::Release);
            let err = engine_err
                .begin_read_only()
                .get_many_by_pk_batch(t, &keys, &cols)
                .unwrap_err();
            assert!(
                matches!(&err, Error::Io(io) if io.op == "read_at"),
                "{label}/{storage:?}: expected Error::Io, got {err:?}"
            );
        }
    }
}
