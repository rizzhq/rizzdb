//! Tests for the chunk cache, point reads and fetches over run format 2, and the cursors of
//! compactions and GC rewrites. Point reads and fetches read the chunks they need
//! (`CacheStats::chunks_read`), at computed positions in dense groups, by galloping or by a
//! linear pass otherwise, across continuations; a compaction copies values by index, building no
//! `Row`, and neither it nor a GC rewrite fills the cache.

#![allow(clippy::unwrap_used)]

use std::collections::BTreeMap;
use std::sync::Arc;

use proptest::prelude::*;
use rizzdb_core::{DataType, Row, TableId, Timestamp, Value};
use rizzdb_log::SimVfs;
use rizzdb_log::files::FileId;
use rizzdb_log::manifest::RunRef;
use rizzdb_lsm::colblock::{BlockFormat, ColumnSpec};
use rizzdb_lsm::compact::{Compaction, CompactionConfig, Picker};
use rizzdb_lsm::group::{GroupBounds, MAX_GROUP_ENTRIES};
use rizzdb_lsm::key::row_key;
use rizzdb_lsm::run::{FetchSearch, encode_row_value, rows_materialized, set_fetch_search};
use rizzdb_lsm::{
    BlockCache, Levels, RunCursor, RunHandle, RunOptions, RunValue, RunWriter, Seek, Tree, key_hash,
};

const TABLE: TableId = TableId::new(7);

type Entry = (u64, u64, Option<Row>);

fn specs() -> Arc<[ColumnSpec]> {
    vec![
        ColumnSpec {
            data_type: DataType::Int64,
            nullable: false,
        },
        ColumnSpec {
            data_type: DataType::Int64,
            nullable: true,
        },
        ColumnSpec {
            data_type: DataType::Text,
            nullable: true,
        },
    ]
    .into()
}

fn row(n: u64) -> Row {
    let n = i64::try_from(n).unwrap();
    Row::new(vec![
        Value::Int64(n),
        if n % 5 == 0 {
            Value::Null
        } else {
            Value::Int64(n % 11)
        },
        Value::text(&format!("pad {n}")),
    ])
}

fn bounds(target: usize, max: usize) -> GroupBounds {
    GroupBounds {
        group_entries: target,
        group_bytes: 1 << 20,
        max_group_entries: max,
        max_group_bytes: rizzdb_lsm::run::DEFAULT_MAX_GROUP_BYTES,
    }
}

fn write(vfs: &SimVfs, id: u64, entries: &[Entry], b: GroupBounds) -> RunRef {
    let o = RunOptions {
        format: BlockFormat::Columns(specs()),
        group_entries: b.group_entries,
        group_bytes: b.group_bytes,
        max_group_entries: b.max_group_entries,
        max_group_bytes: b.max_group_bytes,
        ..RunOptions::default()
    };
    let mut w = RunWriter::new(vfs, FileId(id), Tree::Rows, TABLE, 3, o).unwrap();
    for (s, t, r) in entries {
        let v = r.as_ref().map(encode_row_value);
        w.push(&row_key(*s), Timestamp::new(*t), v.as_deref())
            .unwrap();
    }
    w.finish().unwrap()
}

fn open(vfs: &SimVfs, run: &RunRef, cache: &Arc<BlockCache>) -> Arc<RunHandle> {
    Arc::new(
        RunHandle::open_format(vfs, run, Tree::Rows, TABLE, &BlockFormat::Columns(specs()))
            .unwrap()
            .with_cache(cache.clone()),
    )
}

fn new_cache() -> Arc<BlockCache> {
    Arc::new(BlockCache::new(
        64 << 20,
        rizzdb_core::MemoryManager::unlimited().slot(rizzdb_core::MemoryClass::Cache),
    ))
}

/// Sorted, unique `(seq, ts desc)` entries.
fn sorted(raw: Vec<Entry>) -> Vec<Entry> {
    let map: BTreeMap<(u64, std::cmp::Reverse<u64>), Option<Row>> = raw
        .into_iter()
        .map(|(s, t, r)| ((s, std::cmp::Reverse(t)), r))
        .collect();
    map.into_iter().map(|((s, t), r)| (s, t.0, r)).collect()
}

/// The fetch of `seqs` (ascending) at `at`, projected to `slots` if given.
#[allow(clippy::type_complexity)]
fn fetch(
    h: &RunHandle,
    seqs: &[u64],
    at: u64,
    slots: Option<&[usize]>,
) -> Vec<Option<(Timestamp, Option<RunValue>)>> {
    let keys: Vec<[u8; 8]> = seqs.iter().map(|s| row_key(*s)).collect();
    let refs: Vec<&[u8]> = keys.iter().map(|k| &k[..]).collect();
    let hashes: Vec<u64> = refs.iter().map(|k| key_hash(k)).collect();
    let pending: Vec<usize> = (0..refs.len()).collect();
    let mut out = vec![None; refs.len()];
    h.get_sorted(
        &refs,
        &hashes,
        &pending,
        Timestamp::new(at),
        slots,
        &mut out,
    )
    .unwrap();
    out
}

/// The oracle: the newest entry of `s` at or below `at`, with its row projected to `slots`.
fn oracle(
    entries: &[Entry],
    s: u64,
    at: u64,
    slots: Option<&[usize]>,
) -> Option<(u64, Option<Row>)> {
    entries
        .iter()
        .find(|(q, t, _)| *q == s && *t <= at)
        .map(|(_, t, r)| {
            let r = r.as_ref().map(|r| match slots {
                None => r.clone(),
                Some(slots) => rizzdb_lsm::run::sparse_row(
                    slots,
                    slots.iter().map(|c| r.values().get(*c).cloned()).collect(),
                ),
            });
            (*t, r)
        })
}

fn as_row(v: &Option<RunValue>) -> Option<Row> {
    v.as_ref().map(|v| match v {
        RunValue::Row(r) => r.clone(),
        RunValue::Owner(_) => panic!("a row tree"),
    })
}

fn chunks(cache: &BlockCache) -> u64 {
    cache.stats().chunks_read
}

/// Exit 2 (finding L2; R4-L5): a point read on a clean group with `max_ts ≤ T` reads neither
/// timestamps nor kinds: on a dense group only the needed slots, on a non-dense one the
/// sequences and the needed slots. A whole-row read, which returns the entry's timestamp,
/// reads the timestamps too when the group's timestamps differ.
#[test]
fn point_read_on_a_clean_group_reads_no_timestamps() {
    let vfs = SimVfs::new(1);
    let dense: Vec<Entry> = (0..64).map(|s| (s, 10 + s, Some(row(s)))).collect();
    let gaps: Vec<Entry> = (0..64).map(|s| (3 * s, 10 + s, Some(row(3 * s)))).collect();
    let (rd, rg) = (
        write(&vfs, 1, &dense, bounds(16, 16)),
        write(&vfs, 2, &gaps, bounds(16, 16)),
    );
    for (run, entries, seq, cost) in [(&rd, &dense, 21u64, 2u64), (&rg, &gaps, 63, 3)] {
        let cache = new_cache();
        let h = open(&vfs, run, &cache);
        let dense_group = h.groups().unwrap()[1].dense();
        assert_eq!(dense_group, cost == 2);
        let before = chunks(&cache);
        let got = fetch(&h, &[seq], 1_000, Some(&[0, 2]));
        assert_eq!(chunks(&cache) - before, cost, "seq {seq}");
        let want = oracle(entries, seq, 1_000, Some(&[0, 2])).unwrap();
        assert_eq!(as_row(&got[0].as_ref().unwrap().1), want.1);
        // The whole row with its own timestamp: + timestamps, + the third slot.
        let cache = new_cache();
        let h = open(&vfs, run, &cache);
        let got = h
            .get(
                &row_key(seq),
                key_hash(&row_key(seq)),
                Timestamp::new(1_000),
            )
            .unwrap()
            .unwrap();
        assert_eq!(chunks(&cache), cost + 2);
        assert_eq!(got.0.get(), want.0);
        assert_eq!(as_row(&got.1), Some(row(seq)));
    }
}

/// Exit 2: on a group that is not clean a point read reads the sequences, the timestamps,
/// the kinds and only the slots it needs; a tombstone reads no slot.
#[test]
fn point_read_reads_the_needed_chunks_only() {
    let vfs = SimVfs::new(1);
    let mut entries = Vec::new();
    for s in 0..16u64 {
        entries.push((s, 20, Some(row(s))));
        entries.push((s, 10, if s % 4 == 0 { None } else { Some(row(s + 100)) }));
    }
    let run = write(&vfs, 1, &entries, bounds(32, 32));
    let cache = new_cache();
    let h = open(&vfs, &run, &cache);
    assert!(!h.groups().unwrap()[0].clean);
    let got = fetch(&h, &[5], 15, Some(&[1]));
    assert_eq!(chunks(&cache), 4, "sequences, timestamps, kinds, slot 1");
    assert_eq!(
        as_row(&got[0].as_ref().unwrap().1),
        oracle(&entries, 5, 15, Some(&[1])).unwrap().1
    );
    let cache = new_cache();
    let h = open(&vfs, &run, &cache);
    let got = fetch(&h, &[4], 15, Some(&[0, 1]));
    assert_eq!(got[0].as_ref().unwrap(), &(Timestamp::new(10), None));
    assert_eq!(chunks(&cache), 3, "a tombstone reads no slot");
    let st = cache.stats();
    assert_eq!(st.column_values_decoded, 0);
}

/// Entries with hot sequences (above the lowered `max_group_entries`), versions, tombstones
/// and NULLs.
fn entries_strategy() -> impl Strategy<Value = Vec<Entry>> {
    (
        proptest::collection::vec(
            (
                0u64..300,
                1u64..60,
                proptest::option::weighted(0.85, 0u64..1_000),
            ),
            1..500,
        ),
        proptest::collection::vec(0u64..300, 0..3),
    )
        .prop_map(|(raw, hot)| {
            let mut all: Vec<Entry> = raw
                .into_iter()
                .map(|(s, t, v)| (s, t, v.map(row)))
                .collect();
            for h in hot {
                for t in 100..140 {
                    all.push((h, t, Some(row(h + t))));
                }
            }
            sorted(all)
        })
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    /// R2-M3: a fetch of random ids at a random snapshot equals the oracle, across
    /// continuations (hot sequences continue at `max_group_entries` 16), whole and
    /// projected, by galloping, by the linear pass and by the rule: so the galloping and the
    /// linear fetch agree (`galloping_and_linear_fetch_agree` is the mode loop).
    #[test]
    fn fetch_equals_the_scan_oracle(
        entries in entries_strategy(),
        ids in proptest::collection::btree_set(0u64..310, 1..80),
        at in 0u64..150,
        target in prop_oneof![Just(4usize), Just(16)],
    ) {
        let vfs = SimVfs::new(1);
        let run = write(&vfs, 1, &entries, bounds(target, 16));
        let ids: Vec<u64> = ids.into_iter().collect();
        for mode in [FetchSearch::Auto, FetchSearch::Gallop, FetchSearch::Linear] {
            set_fetch_search(mode);
            let h = open(&vfs, &run, &new_cache());
            for slots in [None, Some(&[2usize, 0][..]), Some(&[1usize, 5][..])] {
                let got = fetch(&h, &ids, at, slots);
                for (k, s) in ids.iter().enumerate() {
                    let want = oracle(&entries, *s, at, slots);
                    let got = got[k].as_ref().map(|(t, v)| (t.get(), as_row(v)));
                    match (&got, &want, slots) {
                        // A projected read of a clean group may report the group's `max_ts`.
                        (Some((_, g)), Some((_, w)), Some(_)) => prop_assert_eq!(g, w, "{:?} id {}", mode, s),
                        _ => prop_assert_eq!(&got, &want, "{:?} id {}", mode, s),
                    }
                }
            }
        }
        set_fetch_search(FetchSearch::Auto);
    }
}

/// M4: the galloping and the linear fetch agree with each other and with the oracle on a
/// table of many groups, for sparse and dense key sets.
#[test]
fn galloping_and_linear_fetch_agree() {
    let vfs = SimVfs::new(1);
    let entries: Vec<Entry> = sorted(
        (0..3_000u64)
            .map(|s| (s * 2, 5 + s % 7, Some(row(s))))
            .chain((0..200u64).map(|s| (s * 30, 3, None)))
            .collect(),
    );
    let run = write(&vfs, 1, &entries, bounds(256, 256));
    for ids in [
        (0..6_000u64).step_by(97).collect::<Vec<_>>(),
        (1_000..1_400u64).collect(),
    ] {
        let mut results = Vec::new();
        for mode in [FetchSearch::Gallop, FetchSearch::Linear, FetchSearch::Auto] {
            set_fetch_search(mode);
            let h = open(&vfs, &run, &new_cache());
            results.push(fetch(&h, &ids, 100, Some(&[0, 1])));
        }
        set_fetch_search(FetchSearch::Auto);
        assert_eq!(results[0], results[1]);
        assert_eq!(results[0], results[2]);
        for (k, s) in ids.iter().enumerate() {
            let want = oracle(&entries, *s, 100, Some(&[0, 1])).map(|(_, r)| r);
            assert_eq!(
                results[0][k].as_ref().map(|(_, v)| as_row(v)),
                want,
                "id {s}"
            );
        }
    }
}

/// The groups a fetch of `ids` touches (the groups holding one of them).
fn touched(h: &RunHandle, ids: &[u64]) -> u64 {
    h.groups()
        .unwrap()
        .iter()
        .filter(|m| ids.iter().any(|s| m.first_seq <= *s && *s <= m.last_seq))
        .count() as u64
}

/// R2-H2: a fetch of `id, f` on a clean table reads at most 3 chunks per touched group
/// (sequences and the two slots), on a settled (deep) and a shallow layout; each chunk is
/// read once per touched group however many ids it serves.
#[test]
fn fetch_reads_at_most_three_chunks_per_touched_group() {
    let vfs = SimVfs::new(1);
    // Every third sequence absent: clean groups that are not dense.
    let entries: Vec<Entry> = (0..20_000u64)
        .filter(|s| s % 3 != 0)
        .map(|s| (s, 7, Some(row(s))))
        .collect();
    for (id, target) in [(1, 4_096usize), (2, 256)] {
        let run = write(&vfs, id, &entries, bounds(target, MAX_GROUP_ENTRIES));
        let cache = new_cache();
        let h = open(&vfs, &run, &cache);
        assert!(h.groups().unwrap().iter().all(|m| m.clean && !m.dense()));
        let ids: Vec<u64> = (0..20_000u64).step_by(37).collect();
        let got = fetch(&h, &ids, 100, Some(&[0, 1]));
        let groups = touched(&h, &ids);
        let found_ids: Vec<u64> = ids
            .iter()
            .zip(&got)
            .filter(|(_, g)| g.is_some())
            .map(|(s, _)| *s)
            .collect();
        // At most 3 a touched group; exactly 3 where an id was found (a group whose ids are
        // all absent reads its sequences at most, if the filter passes one).
        let n = chunks(&cache);
        assert!(
            n <= 3 * groups,
            "target {target}: {n} chunks, {groups} groups"
        );
        assert!(n >= 3 * touched(&h, &found_ids), "target {target}");
        let found = got.iter().filter(|g| g.is_some()).count() as u64;
        assert_eq!(cache.stats().column_values_decoded, 2 * found);
    }
}

/// R4-L5: a fetch reads no sequences chunk in a dense group: per touched group the needed
/// slots when `max_ts ≤ T`, and the timestamps too when `max_ts > T`.
#[test]
fn dense_fetch_reads_no_sequences_chunk() {
    let vfs = SimVfs::new(1);
    let entries: Vec<Entry> = (0..1_000u64).map(|s| (s, 1 + s, Some(row(s)))).collect();
    let run = write(&vfs, 1, &entries, bounds(100, 100));
    let ids: Vec<u64> = (0..1_000u64).step_by(9).collect();
    let cache = new_cache();
    let h = open(&vfs, &run, &cache);
    assert!(h.groups().unwrap().iter().all(|m| m.dense()));
    fetch(&h, &ids, 5_000, Some(&[0, 1]));
    assert_eq!(chunks(&cache), 2 * touched(&h, &ids));
    // At T = 550, groups 5..9 (ts 501..1 000) have max_ts > T: timestamps read there.
    let cache = new_cache();
    let h = open(&vfs, &run, &cache);
    let got = fetch(&h, &ids, 550, Some(&[0, 1]));
    // Per touched group: the two slots where an id is visible, plus the timestamps where
    // `max_ts > T` (groups 5–9; in 6–9 no id is visible, so only the timestamps).
    let mut want = 0;
    for m in h.groups().unwrap().iter() {
        let mine: Vec<u64> = ids
            .iter()
            .copied()
            .filter(|s| m.first_seq <= *s && *s <= m.last_seq)
            .collect();
        if mine.is_empty() {
            continue;
        }
        want += 2 * u64::from(mine.iter().any(|s| *s < 550));
        want += u64::from(m.max_ts.get() > 550);
    }
    assert_eq!(chunks(&cache), want);
    for (k, s) in ids.iter().enumerate() {
        assert_eq!(got[k].is_some(), *s < 550, "id {s}");
    }
}

/// Every entry of `runs` merged, as `(seq, ts, row)`.
fn collect(h: &Arc<RunHandle>) -> Vec<Entry> {
    let mut c = RunCursor::seek(h.clone(), Seek::First).unwrap();
    let mut out = Vec::new();
    while let Some(e) = c.entry() {
        let seq = u64::from_be_bytes(e.key.try_into().unwrap());
        out.push((seq, e.ts.get(), as_row(&e.value().cloned())));
        c.advance().unwrap();
    }
    out
}

/// Two overlapping level-0 runs (versions, tombstones, NULLs, a hot sequence that continues
/// at 16), each opened through `cache`.
fn two_runs(vfs: &SimVfs, cache: &Arc<BlockCache>) -> (Vec<Arc<RunHandle>>, Vec<Entry>) {
    let older: Vec<Entry> = (0..400u64).map(|s| (s, 10, Some(row(s)))).collect();
    let mut newer: Vec<Entry> = (0..400u64)
        .step_by(3)
        .map(|s| (s, 20, if s % 2 == 0 { None } else { Some(row(s + 1)) }))
        .collect();
    newer.extend((0..60u64).map(|t| (999, 100 - t, Some(row(t)))));
    let newer = sorted(newer);
    let a = open(vfs, &write(vfs, 1, &older, bounds(16, 16)), cache);
    let b_ref = write(vfs, 2, &newer, bounds(16, 16));
    let b_pinned = RunHandle::open_format(
        vfs,
        &b_ref,
        Tree::Rows,
        TABLE,
        &BlockFormat::Columns(specs()),
    )
    .unwrap();
    assert!(b_pinned.groups().unwrap().iter().any(|m| m.continued));
    let b = Arc::new(b_pinned.with_cache(cache.clone()));
    let all = sorted(older.into_iter().chain(newer).collect());
    (vec![b, a], all)
}

/// Runs `plan`'s compaction to completion in column format; returns the outputs.
fn run_compaction(
    vfs: &SimVfs,
    plan: rizzdb_lsm::compact::CompactionPlan,
    cache: &Arc<BlockCache>,
) -> Vec<Arc<RunHandle>> {
    let mut job = Compaction::new(plan, &CompactionConfig::default()).with_format(
        BlockFormat::Columns(specs()),
        [bounds(16, 16), bounds(64, 64)],
    );
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(100);
    while !job.is_done() {
        job.step(vfs, &mut || {
            Ok(FileId(
                NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            ))
        })
        .unwrap();
    }
    job.finish()
        .edit
        .added
        .iter()
        .map(|r| open(vfs, r, cache))
        .collect()
}

/// Finding M1 (moved from A4, review of A3–A4 M3): a compaction of row groups copies each
/// value by index (`Column::push_from`) and builds no `Row`; its outputs hold every entry
/// (the horizon keeps every version), the continued sequence included. Fails before: the
/// compaction pushed `EntryRef::value`, a materialized row per put.
#[test]
fn compaction_copies_values_without_rows() {
    let vfs = SimVfs::new(1);
    let cache = new_cache();
    let (runs, all) = two_runs(&vfs, &cache);
    let mut l = vec![Vec::new(); rizzdb_lsm::LEVELS];
    l[0] = runs;
    let levels = Levels::new(Tree::Rows, TABLE, l).unwrap();
    let plan = Picker::level0(&levels, Timestamp::new(1)).unwrap();
    let before = rows_materialized();
    let outputs = run_compaction(&vfs, plan, &cache);
    assert_eq!(
        rows_materialized(),
        before,
        "no row built by the compaction"
    );
    let got: Vec<Entry> = outputs.iter().flat_map(collect).collect();
    assert_eq!(got, all);
    assert!(
        outputs
            .iter()
            .flat_map(|o| o.groups().unwrap().to_vec())
            .any(|m| m.continued),
        "the hot sequence continues in the output"
    );
}

/// R2-M3: a compaction and a GC rewrite copy a continued sequence: below the horizon only its
/// newest version stays; above it every version stays, continued across groups.
#[test]
fn compaction_and_gc_copy_a_continued_sequence() {
    let vfs = SimVfs::new(1);
    let cache = new_cache();
    let entries: Vec<Entry> = sorted(
        (0..50u64)
            .map(|s| (s, 5, Some(row(s))))
            .chain((0..100u64).map(|t| (25, 200 - t, Some(row(t)))))
            .collect(),
    );
    let input = open(&vfs, &write(&vfs, 1, &entries, bounds(16, 16)), &cache);
    assert!(
        input
            .groups()
            .unwrap()
            .iter()
            .filter(|m| m.continued)
            .count()
            >= 5
    );
    let levels = |runs: Vec<Arc<RunHandle>>| {
        let mut l = vec![Vec::new(); rizzdb_lsm::LEVELS];
        l[0] = runs;
        Levels::new(Tree::Rows, TABLE, l).unwrap()
    };
    // Every version kept (horizon 1): merge and GC rewrite.
    let merged = run_compaction(
        &vfs,
        Picker::level0(&levels(vec![input.clone()]), Timestamp::new(1)).unwrap(),
        &cache,
    );
    let gc = run_compaction(
        &vfs,
        Picker::rewrite(&levels(vec![input.clone()]), 0, Timestamp::new(1), |_| true).unwrap(),
        &cache,
    );
    for out in [&merged, &gc] {
        let got: Vec<Entry> = out.iter().flat_map(collect).collect();
        assert_eq!(got, entries);
        assert!(
            out.iter()
                .flat_map(|o| o.groups().unwrap().to_vec())
                .any(|m| m.continued)
        );
    }
    // Horizon 1 000: the hot sequence keeps its newest version only.
    let gc = run_compaction(
        &vfs,
        Picker::rewrite(&levels(vec![input]), 0, Timestamp::new(1_000), |_| true).unwrap(),
        &cache,
    );
    let got: Vec<Entry> = gc.iter().flat_map(collect).collect();
    let want: Vec<Entry> = entries
        .iter()
        .filter(|(s, t, _)| *s != 25 || *t == 200)
        .cloned()
        .collect();
    assert_eq!(got, want);
}

/// Coordinator (review of A3–A4 M3): compaction and GC input cursors read without the cache.
/// Over cold runs a compaction and a GC rewrite leave it empty; over warm ones (chunks a
/// fetch cached) they leave its resident set, its inserts and its hits and misses unchanged.
#[test]
fn compaction_inputs_do_not_fill_the_cache() {
    let vfs = SimVfs::new(1);
    let resident = |c: &BlockCache| {
        let s = c.stats();
        (s.bytes, s.blocks, s.inserts, s.hits, s.misses)
    };
    // Cold: the outputs are opened without a cache so only the inputs could fill it.
    let cold = new_cache();
    let (runs, _) = two_runs(&vfs, &cold);
    let mut l = vec![Vec::new(); rizzdb_lsm::LEVELS];
    l[0] = runs.clone();
    let levels = Levels::new(Tree::Rows, TABLE, l).unwrap();
    let out_cache = new_cache();
    run_compaction(
        &vfs,
        Picker::level0(&levels, Timestamp::new(1)).unwrap(),
        &out_cache,
    );
    run_compaction(
        &vfs,
        Picker::rewrite(&levels, 0, Timestamp::new(1), |_| true).unwrap(),
        &out_cache,
    );
    assert_eq!(resident(&cold), (0, 0, 0, 0, 0));
    // Warm: a fetch caches some chunks first.
    let warm = new_cache();
    let vfs2 = SimVfs::new(2);
    let (runs, _) = two_runs(&vfs2, &warm);
    fetch(
        &runs[1],
        &(0..400).step_by(41).collect::<Vec<_>>(),
        50,
        Some(&[0, 2]),
    );
    let before = resident(&warm);
    assert!(before.1 > 0);
    let mut l = vec![Vec::new(); rizzdb_lsm::LEVELS];
    l[0] = runs;
    let levels = Levels::new(Tree::Rows, TABLE, l).unwrap();
    run_compaction(
        &vfs2,
        Picker::level0(&levels, Timestamp::new(1)).unwrap(),
        &out_cache,
    );
    run_compaction(
        &vfs2,
        Picker::rewrite(&levels, 0, Timestamp::new(1), |_| true).unwrap(),
        &out_cache,
    );
    assert_eq!(resident(&warm), before);
    // Review of A5 (4): a level-0 compaction with a non-empty overlap level (its level
    // cursor isolated too), over warm runs.
    let vfs3 = SimVfs::new(3);
    let (runs, _) = two_runs(&vfs3, &warm);
    fetch(
        &runs[0],
        &(0..400).step_by(29).collect::<Vec<_>>(),
        50,
        Some(&[0, 1]),
    );
    fetch(
        &runs[1],
        &(0..400).step_by(31).collect::<Vec<_>>(),
        50,
        Some(&[0, 2]),
    );
    let before = resident(&warm);
    let mut l = vec![Vec::new(); rizzdb_lsm::LEVELS];
    l[0] = vec![runs[0].clone()];
    l[1] = vec![runs[1].clone()];
    let levels = Levels::new(Tree::Rows, TABLE, l).unwrap();
    let plan = Picker::level0(&levels, Timestamp::new(1)).unwrap();
    assert_eq!(plan.overlaps.len(), 1, "the level-1 run overlaps");
    run_compaction(&vfs3, plan, &out_cache);
    assert_eq!(resident(&warm), before);
}

/// Review of A5 (1): a compaction's output groups pass every chunk rule on the cache path,
/// G13 included, with NULLs and with a slot nulled by data removal (`with_nulled`): the zones
/// of the copied columns count NULLs, never their placeholder values, and the directory
/// equals the one recomputed from the chunks.
#[test]
fn compaction_outputs_pass_the_chunk_rules() {
    use rizzdb_lsm::group::ChunkId;
    let vfs = SimVfs::new(1);
    let cache = new_cache();
    let (runs, _) = two_runs(&vfs, &cache);
    let mut l = vec![Vec::new(); rizzdb_lsm::LEVELS];
    l[0] = runs;
    let levels = Levels::new(Tree::Rows, TABLE, l).unwrap();
    let plan = Picker::level0(&levels, Timestamp::new(1)).unwrap();
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(500);
    let mut job = Compaction::new(plan, &CompactionConfig::default())
        .with_format(
            BlockFormat::Columns(specs()),
            [bounds(16, 16), bounds(64, 64)],
        )
        .with_nulled(vec![2]);
    while !job.is_done() {
        job.step(&vfs, &mut || {
            Ok(FileId(
                NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            ))
        })
        .unwrap();
    }
    let out = job.finish();
    assert!(out.stats.values_nulled > 0);
    for r in &out.edit.added {
        let h = open(&vfs, r, &new_cache());
        for (g, m) in h.groups().unwrap().iter().enumerate() {
            let mut ids = vec![ChunkId::Sequences, ChunkId::Timestamps];
            if !m.clean {
                ids.push(ChunkId::Kinds);
            }
            ids.extend((0..m.slots).map(ChunkId::Slot));
            for c in ids {
                h.chunk(g, c)
                    .unwrap_or_else(|e| panic!("group {g} chunk {c:?}: {e:?}"));
            }
            let block = h.read_block(g).unwrap();
            let checked = block.column_block().unwrap();
            assert_eq!(&checked.recomputed_meta(&specs(), m), m);
            assert!(
                (0..checked.columns[2].len()).all(|j| !checked.columns[2].validity()[j]),
                "slot 2 nulled"
            );
        }
    }
}

/// Review of A5 (2): `Levels::versions` (GC's `retained_values`) reads a format-2 run by the
/// point path: per key the chunks of the groups holding it, however large they are (no group
/// is rebuilt), every version newest first, across a continuation.
#[test]
fn versions_read_the_point_path() {
    let vfs = SimVfs::new(1);
    let mut cost = Vec::new();
    for (id, target) in [(1u64, 64usize), (2, 4_096)] {
        let entries: Vec<Entry> = sorted(
            (0..8_000u64)
                .map(|s| (s, 5, Some(row(s))))
                .chain((0..3u64).map(|v| (4_000, 10 + v, Some(row(v)))))
                .collect(),
        );
        let cache = new_cache();
        let h = open(
            &vfs,
            &write(&vfs, id, &entries, bounds(target, target)),
            &cache,
        );
        let mut l = vec![Vec::new(); rizzdb_lsm::LEVELS];
        l[0] = vec![h];
        let levels = Levels::new(Tree::Rows, TABLE, l).unwrap();
        let key = row_key(4_000);
        let before = chunks(&cache);
        let got = levels.versions(&key, key_hash(&key)).unwrap();
        cost.push(chunks(&cache) - before);
        let want: Vec<(u64, Option<Row>)> = entries
            .iter()
            .filter(|(s, _, _)| *s == 4_000)
            .map(|(_, t, r)| (*t, r.clone()))
            .collect();
        let got: Vec<(u64, Option<Row>)> = got.iter().map(|(t, v)| (t.get(), as_row(v))).collect();
        assert_eq!(got, want);
    }
    // Sequences, timestamps, kinds and the three slots: the same for groups of 64 and 4 096.
    assert_eq!(cost, [6, 6]);
    // A continued sequence: its 60 versions across groups of 16.
    let vfs = SimVfs::new(2);
    let cache = new_cache();
    let (runs, all) = two_runs(&vfs, &cache);
    let mut l = vec![Vec::new(); rizzdb_lsm::LEVELS];
    l[0] = runs;
    let levels = Levels::new(Tree::Rows, TABLE, l).unwrap();
    let key = row_key(999);
    let got = levels.versions(&key, key_hash(&key)).unwrap();
    let want: Vec<u64> = all.iter().filter(|e| e.0 == 999).map(|e| e.1).collect();
    assert_eq!(got.iter().map(|(t, _)| t.get()).collect::<Vec<_>>(), want);
    assert_eq!(want.len(), 60);
}

/// Review of A5 (8): a point read without the timestamp (`RunHandle::get_value`, the
/// row-tree reads of `TableReader::get` and `get_by_key`) on a clean group with `max_ts ≤ T`
/// reads no timestamps: the slots on a dense group, the sequences too on a non-dense one.
#[test]
fn untimed_point_read_reads_no_timestamps() {
    let vfs = SimVfs::new(1);
    let dense: Vec<Entry> = (0..64).map(|s| (s, 10 + s, Some(row(s)))).collect();
    let gaps: Vec<Entry> = (0..64).map(|s| (3 * s, 10 + s, Some(row(3 * s)))).collect();
    for (id, entries, seq, cost) in [(1, &dense, 21u64, 3u64), (2, &gaps, 63, 4)] {
        let cache = new_cache();
        let h = open(&vfs, &write(&vfs, id, entries, bounds(16, 16)), &cache);
        let key = row_key(seq);
        let got = h
            .get_value(&key, key_hash(&key), Timestamp::new(1_000))
            .unwrap()
            .unwrap();
        assert_eq!(as_row(&got), Some(row(seq)));
        assert_eq!(chunks(&cache), cost, "seq {seq}");
    }
}

/// Review of A5 (6): dropping a run handle evicts every chunk it cached, the last slot's
/// included.
#[test]
fn dropping_a_run_evicts_its_chunks() {
    use rizzdb_lsm::group::ChunkId;
    let vfs = SimVfs::new(1);
    let mut entries: Vec<Entry> = (0..200u64).map(|s| (s, 5, Some(row(s)))).collect();
    entries.push((300, 9, None));
    let cache = new_cache();
    let h = open(&vfs, &write(&vfs, 1, &entries, bounds(16, 16)), &cache);
    for (g, m) in h.groups().unwrap().iter().enumerate() {
        let mut ids = vec![ChunkId::Sequences, ChunkId::Timestamps];
        if !m.clean {
            ids.push(ChunkId::Kinds);
        }
        ids.extend((0..m.slots).map(ChunkId::Slot));
        for c in ids {
            h.chunk(g, c).unwrap();
        }
    }
    let s = cache.stats();
    assert!(s.blocks > 3 * h.groups().unwrap().len() as u64 && s.bytes > 0);
    drop(h);
    let s = cache.stats();
    assert_eq!((s.bytes, s.blocks), (0, 0));
}
