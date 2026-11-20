//! Exit criteria 1, 4 and 5: the engine equals the model on generated histories (with GC), and
//! recovers after a crash to a model state between the last acknowledged and last written commit.

#![allow(clippy::unwrap_used)]

mod common;

use std::sync::Arc;

use nexdb_core::{Error, TableId, Timestamp};
use nexdb_log::{DurableConfig, SimVfs};
use nexdb_model::history::{HistoryConfig, OpResult, execute, execute_steps, generate};
use nexdb_model::{Model, seed};
use nexdb_txn::{Engine, EngineConfig, TestHooks};
use rand::{Rng, SeedableRng};
use rand_chacha::ChaCha8Rng;

const ITEMS: TableId = TableId::ZERO;

/// The suites' engine (Phase 13b exit criterion 1): LSM tables with tiny settings (memtable
/// 4 KiB, run target 16 KiB, L0 trigger 2), so every history freezes, flushes and compacts;
/// `EngineTarget` runs `maintain_storage()` after random commits; streams of 3-row batches.
fn config() -> EngineConfig {
    EngineConfig {
        durable: DurableConfig {
            segment_size: 4096,
            phase_probe: None,
            ..DurableConfig::default()
        },
        row_storage: nexdb_txn::RowStorage::Lsm,
        lsm: nexdb_txn::LsmConfig::tiny(),
        // Phase 21 item 8a: batch streams of a few rows, so every scan the target streams
        // spans several batches and carry-overs.
        stream_batch_rows: 3,
        ..EngineConfig::default()
    }
}

/// The reference authority (the oracle): suites that assert its physical GC effects.
fn reference_config() -> EngineConfig {
    EngineConfig {
        row_storage: nexdb_txn::RowStorage::Reference,
        ..config()
    }
}

/// Phase 15: column-primary tables with the same tiny settings (column blocks of 16 entries or
/// 1 KiB), so every history writes multi-block column runs.
fn column_config() -> EngineConfig {
    EngineConfig {
        row_storage: nexdb_txn::RowStorage::Column,
        ..config()
    }
}

fn history_config() -> HistoryConfig {
    HistoryConfig {
        gc_ratio: 0.05,
        ..HistoryConfig::default()
    }
}

#[test]
fn engine_matches_model_on_10k_histories() {
    engine_matches_model(10_000, config());
}

/// Phase 15 exit criterion 2: the same with column-primary tables.
#[test]
fn column_engine_matches_model_on_3k_histories() {
    engine_matches_model(3_000, column_config());
}

/// Phase 16 exit criterion 2: histories with `ADD`, `RENAME` and `DROP COLUMN` of `items`
/// between and across transactions (writers straddling them fail with `SchemaChanged` exactly
/// as in the model; every snapshot reads its own schema), on reference, LSM and column tables
/// (tiny settings), with flushes and compactions across the DDL, and a reopen at the end that
/// reads the same rows.
#[test]
fn ddl_histories_match_the_model_on_every_storage() {
    let history = HistoryConfig {
        gc_ratio: 0.05,
        range_ratio: 0.3,
        ddl_ratio: 0.04,
        ..HistoryConfig::default()
    };
    let mut ddl = 0;
    let mut schema_changed = 0;
    for (cfg, n) in [
        (reference_config(), 300),
        (config(), 300),
        (column_config(), 300),
    ] {
        seed::for_each_seed(n, |s| {
            let ops = generate(s, &history);
            ddl += ops
                .iter()
                .filter(|o| matches!(o, nexdb_model::history::Op::AlterItems { .. }))
                .count();
            let expected = execute(&mut Model::new(), &ops);
            let vfs = SimVfs::new(s);
            let engine = Engine::create(Arc::new(vfs.clone()), cfg.clone()).unwrap();
            let actual = execute(&mut common::EngineTarget::new(&engine), &ops);
            for (i, (a, b)) in actual.iter().zip(&expected).enumerate() {
                assert_eq!(a, b, "{:?} op {i}: {:?}", cfg.row_storage, ops[i]);
            }
            schema_changed += expected
                .iter()
                .filter(|r| {
                    matches!(
                        r,
                        nexdb_model::history::OpResult::CommitFailed(Error::SchemaChanged { .. })
                    )
                })
                .count();
            let rows = engine.begin_read_only().scan(ITEMS).unwrap();
            drop(engine);
            let reopened = Engine::open(Arc::new(vfs), cfg.clone()).unwrap();
            assert_eq!(
                reopened.begin_read_only().scan(ITEMS).unwrap(),
                rows,
                "{:?}: rows after a reopen",
                cfg.row_storage
            );
        });
    }
    if seed::env_seed().is_none() {
        assert!(ddl > 100, "DDL ops: {ddl}");
        assert!(
            schema_changed > 10,
            "SchemaChanged commits: {schema_changed}"
        );
    }
}

/// Phase 21 item 5: batched point reads (`Txn::get_many`, `get_many_columns`: live,
/// deleted, updated, never committed and never allocated `RowId`s, through each storage's
/// `multi_get`) and key ranges (`key_range` cursors) equal the model's at the same snapshot,
/// with schema changes in between, on reference, LSM and column tables.
#[test]
fn batched_reads_match_the_model_on_every_storage() {
    let history = HistoryConfig {
        gc_ratio: 0.05,
        range_ratio: 0.3,
        ddl_ratio: 0.02,
        get_many_ratio: 0.4,
        ..HistoryConfig::default()
    };
    let mut get_many = 0;
    for (cfg, n) in [
        (reference_config(), 200),
        (config(), 200),
        (column_config(), 200),
    ] {
        seed::for_each_seed(n, |s| {
            let ops = generate(s, &history);
            get_many += ops
                .iter()
                .filter(|o| matches!(o, nexdb_model::history::Op::GetMany { .. }))
                .count();
            let expected = execute(&mut Model::new(), &ops);
            let engine = Engine::create(Arc::new(SimVfs::new(s)), cfg.clone()).unwrap();
            let actual = execute(&mut common::EngineTarget::new(&engine), &ops);
            for (i, (a, b)) in actual.iter().zip(&expected).enumerate() {
                assert_eq!(a, b, "{:?} op {i}: {:?}", cfg.row_storage, ops[i]);
            }
        });
    }
    if seed::env_seed().is_none() {
        assert!(get_many > 1_000, "GetMany ops: {get_many}");
    }
}

/// Phase 24 item 7 (exit 6): histories with filtered facet counts (`Op::FacetCounts`:
/// filters, disjunctive selections, several indexes on `lines`, own writes of the open
/// transaction) and bitmap scans (`Op::BitmapQuery`) over `items(category)`, `lines(sku)` and
/// `lines(day)`, mixed with `lines` and `items` writes, patches, GC, index rebuilds and (in a
/// third of the histories) `items` DDL, equal the model, which counts its own rows with the
/// disjunctive rule, on reference, LSM and column tables. Requests with no counted column
/// check `matched`. Phase 24b item 9 (exit 7): also the `lines` facet index (`sku` and four
/// banded positions of four types), created and dropped by the history, read by band
/// numbers; the model bands its own rows. The kinds are counted over a fixed seed set.
#[test]
fn facet_histories_match_the_model_on_every_storage() {
    // About a quarter of three local runs' smallest counts (50 and 584).
    const LINES_ONE_DIRTY: usize = 12;
    const LINES_AFTER_REBUILD: usize = 140;
    use nexdb_model::history::{FacetTable, Op};
    let plain = HistoryConfig {
        gc_ratio: 0.05,
        lines_ratio: 0.4,
        facet_ratio: 0.4,
        index_ratio: 0.05,
        ..HistoryConfig::default()
    };
    let ddl = HistoryConfig {
        ddl_ratio: 0.02,
        ..plain.clone()
    };
    let (mut reads, mut fallbacks, mut index_fallbacks) = (0, 0, 0);
    // Review of items 7–8b (L6): lines counts with one index dirty and the other clean, and
    // lines reads after a `lines(sku)` rebuild.
    let (mut one_dirty, mut rebuilds, mut after_rebuild) = (0, 0, 0);
    let mut seen = std::collections::BTreeMap::<&str, usize>::new();
    // Phase 24b (exit 7): the kinds below are counted over a fixed seed set (deterministic,
    // as Phase 24 item 1's), then a tenth as many random seeds are checked, not counted.
    let fixed = seed::fixed_seeds(150, FACET_COVERAGE_MASTER);
    let counted: std::collections::BTreeSet<u64> = fixed.iter().copied().collect();
    let seeds = match seed::env_seed() {
        Some(s) => vec![s],
        None => fixed.into_iter().chain(seed::history_seeds(15)).collect(),
    };
    for cfg in [reference_config(), config(), column_config()] {
        seed::for_seeds(seeds.clone(), |s| {
            let history = if s.is_multiple_of(3) { &ddl } else { &plain };
            let ops = generate(s, history);
            let expected = execute(&mut Model::new(), &ops);
            let engine = Engine::create(Arc::new(SimVfs::new(s)), cfg.clone()).unwrap();
            let mut target = common::EngineTarget::new(&engine);
            let actual = execute(&mut target, &ops);
            for (i, (a, b)) in actual.iter().zip(&expected).enumerate() {
                assert_eq!(a, b, "{:?} seed {s} op {i}: {:?}", cfg.row_storage, ops[i]);
                if !counted.contains(&s) {
                    continue;
                }
                let kind = match (&ops[i], b) {
                    // Phase 24b: the `lines` facet index's DDL and reads.
                    (Op::CreateFacet, OpResult::Altered) => "create facet",
                    (Op::DropFacet, OpResult::Altered) => "drop facet",
                    (
                        Op::FacetCounts {
                            table: FacetTable::LinesFacet,
                            filters,
                            selections,
                            counts,
                            ..
                        },
                        OpResult::FacetCounts { matched, .. },
                    ) if *matched > 0
                        && filters
                            .iter()
                            .chain(selections)
                            .map(|(p, _)| *p)
                            .chain(counts.iter().copied())
                            .any(|p| p > 0) =>
                    {
                        "facet index counts with a banded position"
                    }
                    (
                        Op::BitmapQuery {
                            table: FacetTable::LinesFacet,
                            ..
                        },
                        OpResult::Rows(rows),
                    ) if !rows.is_empty() => "facet index bitmap scan with rows",
                    (
                        Op::FacetCounts {
                            table: FacetTable::LinesFacet,
                            ..
                        }
                        | Op::BitmapQuery {
                            table: FacetTable::LinesFacet,
                            ..
                        },
                        OpResult::Failed(Error::NotCovered { .. }),
                    ) => "facet index read after its drop",
                    (
                        Op::FacetCounts {
                            table: FacetTable::LinesFacet,
                            ..
                        }
                        | Op::BitmapQuery {
                            table: FacetTable::LinesFacet,
                            ..
                        },
                        OpResult::Failed(Error::UnknownIndex { .. }),
                    ) => "facet index read before its creation",
                    (
                        Op::FacetCounts {
                            table: FacetTable::Lines,
                            filters,
                            selections,
                            counts,
                            ..
                        },
                        OpResult::FacetCounts { matched, .. },
                    ) if *matched > 0 => {
                        let mut positions: Vec<u8> = filters
                            .iter()
                            .chain(selections)
                            .map(|(p, _)| *p)
                            .chain(counts.iter().copied())
                            .collect();
                        positions.sort_unstable();
                        positions.dedup();
                        if positions.len() > 1 {
                            "lines counts over two indexes"
                        } else {
                            "lines counts over one index"
                        }
                    }
                    (Op::FacetCounts { counts, .. }, OpResult::FacetCounts { matched, .. })
                        if counts.is_empty() && *matched > 0 =>
                    {
                        "matched only"
                    }
                    (Op::FacetCounts { selections, .. }, OpResult::FacetCounts { .. })
                        if !selections.is_empty() =>
                    {
                        "counts with selections"
                    }
                    (Op::BitmapQuery { .. }, OpResult::Rows(rows)) if !rows.is_empty() => {
                        "bitmap scan with rows"
                    }
                    _ => continue,
                };
                *seen.entry(kind).or_default() += 1;
            }
            reads += target.facet_reads;
            fallbacks += target.facet_fallbacks;
            index_fallbacks += target.facet_index_fallbacks;
            one_dirty += target.lines_one_dirty;
            rebuilds += target.lines_rebuilds;
            after_rebuild += target.lines_reads_after_rebuild;
        });
    }
    eprintln!(
        "{seen:#?} engine reads {reads}, scan fallbacks {fallbacks}, one index dirty \
         {one_dirty}, lines rebuilds {rebuilds}, reads after one {after_rebuild}, facet index \
         fallbacks {index_fallbacks}"
    );
    // Review of items 9–10 (M1): the facet index answers every read the model expects it to
    // (no read may fall back to the scan, whose answer is the model's own banding: a
    // disconnected or rebuilt facet index would otherwise pass unseen).
    assert_eq!(
        index_fallbacks, 0,
        "facet index reads answered by the scan fallback"
    );
    if seed::env_seed().is_none() {
        assert_eq!(seen.len(), 11, "every kind: {seen:?}");
        assert!(
            seen.iter().all(|(k, n)| *n
                >= if k.starts_with("facet") || k.ends_with("facet") {
                    5
                } else {
                    20
                }),
            "each kind over the fixed set (master {FACET_COVERAGE_MASTER:#x}): {seen:?}"
        );
        assert!(
            reads > 10 * fallbacks.max(1),
            "{reads} engine reads, {fallbacks} fallbacks"
        );
        assert!(
            one_dirty >= LINES_ONE_DIRTY && rebuilds > 0 && after_rebuild >= LINES_AFTER_REBUILD,
            "one index dirty {one_dirty}, rebuilds {rebuilds}, reads after a rebuild {after_rebuild}"
        );
    }
}

/// The master seed of `facet_histories_match_the_model_on_every_storage`'s fixed coverage set
/// (Phase 24b item 9).
const FACET_COVERAGE_MASTER: u64 = 0x24b9;

/// Phase 22 item 10 (exit 7): histories with the `lines` table (composite key `(order_id,
/// line)`, `Decimal(12, 2)`, `Date`, nullable `Timestamp`): inserts, full updates, deletes,
/// `update_columns` patches of `lines` and `items`, point reads by the composite key, one-order
/// prefix ranges and ranges with one- or two-component bounds, equal the model (whose ranges
/// are on value tuples, independent of the key encoding) on reference, LSM and column tables;
/// a third of the histories also alter `items` (then without `items` patches).
#[test]
fn lines_histories_match_the_model_on_every_storage() {
    use nexdb_model::history::Op;
    let plain = HistoryConfig {
        gc_ratio: 0.05,
        range_ratio: 0.2,
        lines_ratio: 0.4,
        ..HistoryConfig::default()
    };
    let ddl = HistoryConfig {
        ddl_ratio: 0.02,
        ..plain.clone()
    };
    // What ran (code review of item 10, L4): patches applied and refused, ranges with an
    // excluded two-component bound and several rows, prefix ranges with rows, on both tables.
    // Per storage (code review of item 11).
    let mut seen = std::collections::BTreeMap::<(String, &str), usize>::new();
    let two_excluded = |b: &[&std::ops::Bound<usize>]| {
        b.iter()
            .any(|b| matches!(b, std::ops::Bound::Excluded(n) if *n == 2))
    };
    // Phase 24 item 1 (the flaky coverage count): the kinds are counted over a fixed set of
    // 300 histories per storage, the same on every run, so the bound below is checked once
    // for that set and cannot fail by the draw of a run's master seed; the random histories
    // of `history_seeds` still run the differential. With `NEXDB_SEED` only that history runs.
    let fixed = seed::env_seed().is_none();
    for cfg in [reference_config(), config(), column_config()] {
        let mut run = |s: u64, count: bool| {
            let history = if s.is_multiple_of(3) { &ddl } else { &plain };
            let ops = generate(s, history);
            let expected = execute(&mut Model::new(), &ops);
            let engine = Engine::create(Arc::new(SimVfs::new(s)), cfg.clone()).unwrap();
            let actual = execute(&mut common::EngineTarget::new(&engine), &ops);
            for (i, (a, b)) in actual.iter().zip(&expected).enumerate() {
                assert_eq!(a, b, "{:?} seed {s} op {i}: {:?}", cfg.row_storage, ops[i]);
                let rows = match b {
                    OpResult::Rows(r) => r.len(),
                    _ => 0,
                };
                let kind = match &ops[i] {
                    Op::UpdateColumns { .. } if *b == OpResult::Done => "patch applied",
                    Op::UpdateColumns { .. } if matches!(b, OpResult::Failed(_)) => "patch refused",
                    Op::LinesScanRange { lower, upper, .. }
                        if rows > 1
                            && two_excluded(&[
                                &lower.as_ref().map(Vec::len),
                                &upper.as_ref().map(Vec::len),
                            ]) =>
                    {
                        "lines range, excluded two-component bound"
                    }
                    Op::CodeScanRange { lower, upper, .. }
                        if rows > 1
                            && two_excluded(&[
                                &lower.as_ref().map(|(_, d)| 1 + usize::from(d.is_some())),
                                &upper.as_ref().map(|(_, d)| 1 + usize::from(d.is_some())),
                            ]) =>
                    {
                        "codes range, excluded two-component bound"
                    }
                    Op::ScanPrefix { .. } if rows > 0 => "lines prefix",
                    Op::CodeScanPrefix { .. } if rows > 0 => "codes prefix",
                    Op::LineInsert { order, .. }
                        if *order < 0 && matches!(b, OpResult::Inserted(_)) =>
                    {
                        "negative order inserted"
                    }
                    _ => continue,
                };
                if count {
                    *seen
                        .entry((format!("{:?}", cfg.row_storage), kind))
                        .or_default() += 1;
                }
            }
        };
        if fixed {
            seed::for_seeds(seed::fixed_seeds(300, COVERAGE_MASTER), |s| run(s, true));
        }
        seed::for_each_seed(300, |s| run(s, false));
    }
    eprintln!("{seen:#?}");
    if fixed {
        assert_eq!(
            seen.len(),
            3 * 7,
            "every kind on every storage over the fixed set (master {COVERAGE_MASTER:#x}): {seen:?}"
        );
        assert!(
            seen.values().all(|n| *n >= 5),
            "each kind at least 5 times over the fixed set (master {COVERAGE_MASTER:#x}): {seen:?}"
        );
    }
}

/// Phase 24 item 1: the master seed of `lines_histories_match_the_model_on_every_storage`'s
/// fixed coverage set (any constant; this one is the phase number).
const COVERAGE_MASTER: u64 = 0x24;

/// Code review of item 11, M2: insert-only histories with `lines_ratio` (the append-only
/// columnar test authority's histories) draw only inserts and reads of `lines` and `codes`, no
/// deletes, updates or patches, and equal the model on the reference and LSM storages.
#[test]
fn insert_only_lines_histories_write_only_inserts() {
    use nexdb_model::history::Op;
    let history = HistoryConfig {
        insert_only: true,
        lines_ratio: 0.4,
        ..HistoryConfig::default()
    };
    let mut inserts = 0;
    for cfg in [reference_config(), config()] {
        seed::for_each_seed(100, |s| {
            let ops = generate(s, &history);
            for op in &ops {
                assert!(
                    !matches!(
                        op,
                        Op::LineUpdate { .. }
                            | Op::LineDelete { .. }
                            | Op::CodeDelete { .. }
                            | Op::UpdateColumns { .. }
                            | Op::Update { .. }
                            | Op::Delete { .. }
                    ),
                    "seed {s}: {op:?}"
                );
                inserts += usize::from(matches!(op, Op::LineInsert { .. } | Op::CodeInsert { .. }));
            }
            let expected = execute(&mut Model::new(), &ops);
            let engine = Engine::create(Arc::new(SimVfs::new(s)), cfg.clone()).unwrap();
            let actual = execute(&mut common::EngineTarget::new(&engine), &ops);
            for (i, (a, b)) in actual.iter().zip(&expected).enumerate() {
                assert_eq!(a, b, "{:?} seed {s} op {i}: {:?}", cfg.row_storage, ops[i]);
            }
        });
    }
    if seed::env_seed().is_none() {
        assert!(inserts > 500, "lines and codes inserts: {inserts}");
    }
}

/// The same on the reference authority, which also leaves exactly one version per live row
/// after a GC without pins (a physical effect the LSM leaves to its compactions).
#[test]
fn reference_engine_matches_model_on_2k_histories() {
    engine_matches_model(2_000, reference_config());
}

fn engine_matches_model(histories: usize, cfg: EngineConfig) {
    let lsm = cfg.row_storage.is_lsm();
    let (mut flushes, mut compactions, mut without_flush) = (0, 0, 0);
    seed::for_each_seed(histories, |s| {
        let ops = generate(s, &history_config());
        let expected = execute(&mut Model::new(), &ops);
        let mut cfg = cfg.clone();
        // Work item 9: checkpoints that keep small memtables in the WAL (the standard bound),
        // and small bounds, so held and bound-frozen memtables mix (and the checkpoint task
        // runs every few KiB of WAL).
        cfg.lsm.checkpoint_wal_bytes =
            [cfg.lsm.checkpoint_wal_bytes, 2_048, 8_192][(s % 3) as usize];
        let engine = Engine::create(Arc::new(SimVfs::new(s)), cfg).unwrap();
        let actual = execute(&mut common::EngineTarget::new(&engine), &ops);
        for (i, (a, b)) in actual.iter().zip(&expected).enumerate() {
            assert_eq!(a, b, "op {i}: {:?}", ops[i]);
        }
        assert_eq!(
            engine.pin_count(),
            0,
            "all transactions released their pins"
        );
        engine.gc();
        let live: usize = engine.begin().scan(ITEMS).unwrap().len();
        if lsm {
            let stats = engine.lsm_stats();
            flushes += stats.flushes;
            compactions += stats.compactions;
            without_flush += usize::from(stats.flushes == 0);
        } else {
            assert_eq!(
                engine.version_count(ITEMS),
                live,
                "GC without pins leaves one version per live row"
            );
        }
    });
    eprintln!(
        "flushes {flushes}, compactions {compactions}, histories without a flush {without_flush}"
    );
    if lsm && seed::env_seed().is_none() {
        assert!(
            flushes >= histories as u64 && compactions >= histories as u64 / 4,
            "storage work ran: {flushes} flushes, {compactions} compactions"
        );
        // Short histories may not fill a memtable: at most 2 % without a flush (about 1 %
        // observed at 10 000 histories).
        assert!(
            without_flush * 50 <= histories,
            "{without_flush} of {histories} histories without a flush"
        );
    }
}

#[test]
fn gc_ratio_zero_reproduces_phase_0_histories() {
    for s in 0..50 {
        let with_gc = HistoryConfig {
            gc_ratio: 0.0,
            ..HistoryConfig::default()
        };
        assert_eq!(
            generate(s, &with_gc),
            generate(s, &HistoryConfig::default())
        );
    }
}

#[test]
fn engine_recovers_after_crash_to_a_model_state() {
    seed::for_each_seed(300, |s| {
        let mut rng = ChaCha8Rng::seed_from_u64(s);
        let ops = generate(s, &history_config());
        let mut model = Model::new();
        execute(&mut model, &ops);
        let vfs = SimVfs::new(rng.random());
        let engine = Engine::create(Arc::new(vfs.clone()), config()).unwrap();
        // Leave room for create_table (append + sync), then halt somewhere in the commits.
        vfs.halt_after(rng.random_range(10..200));
        // Whether the halt had been reached after each operation.
        let mut halted = Vec::with_capacity(ops.len());
        let results = execute_steps(&mut common::EngineTarget::new(&engine), &ops, |_, _| {
            halted.push(vfs.halted());
        });
        // Only the halt fails an operation with `Io`: an `Io` before it (a lost or deleted
        // run file) is an engine bug, not the crash.
        for (i, r) in results.iter().enumerate() {
            if matches!(
                r,
                OpResult::Failed(Error::Io { .. }) | OpResult::CommitFailed(Error::Io { .. })
            ) {
                assert!(
                    halted[i],
                    "op {i} ({:?}) failed with {r:?} before the halt",
                    ops[i]
                );
            }
        }
        let acked = results
            .iter()
            .filter_map(|r| match r {
                OpResult::Committed(Some(ts)) => Some(ts.get()),
                _ => None,
            })
            .max()
            .unwrap_or(1);
        let unknown = results.contains(&OpResult::CommitFailed(Error::CommitOutcomeUnknown));
        let written = acked + u64::from(unknown);
        if unknown {
            assert!(engine.poisoned());
            // Every commit after the unknown outcome fails as poisoned.
            let first = results
                .iter()
                .position(|r| *r == OpResult::CommitFailed(Error::CommitOutcomeUnknown))
                .unwrap();
            for r in &results[first + 1..] {
                assert!(
                    !matches!(
                        r,
                        OpResult::Committed(Some(_))
                            | OpResult::CommitFailed(Error::WriteConflict { .. })
                    ),
                    "{r:?} after CommitOutcomeUnknown"
                );
            }
        }
        drop(engine);
        let recovered = Engine::open(Arc::new(vfs.crash(rng.random())), config()).unwrap();
        let k = recovered.visible_ts().get();
        assert!(
            acked <= k && k <= written,
            "recovered {k}, acknowledged {acked}, written {written}"
        );
        let expected = model.versions_at(ITEMS, Timestamp::new(k)).unwrap();
        assert_eq!(
            recovered.latest_versions(ITEMS).unwrap(),
            expected,
            "rows with their commit timestamps"
        );
        // A commit after recovery works and gets the next timestamp.
        let mut txn = recovered.begin();
        let row = nexdb_model::history::RowSpec {
            category: std::sync::Arc::from("r"),
            value: None,
            payload: None,
        }
        .to_row(1_000);
        txn.insert(ITEMS, row).unwrap();
        assert_eq!(txn.commit(), Ok(Some(Timestamp::new(k + 1))));
    });
}

/// Phase 20 exit criterion 3 (the model with durability modes): histories whose commits are
/// randomly `Async` or `Sync`, halted and crashed anywhere. The recovered state equals the model
/// at a prefix `k` of the commit order that contains every acknowledged `Sync` commit; `Async`
/// commits after it may be lost (only together with everything after them), and nothing beyond
/// what was written is recovered.
#[test]
fn async_and_sync_histories_recover_to_a_prefix() {
    let (mut lost_async, mut runs) = (0usize, 0usize);
    seed::for_each_seed(300, |s| {
        let mut rng = ChaCha8Rng::seed_from_u64(s);
        let ops = generate(s, &history_config());
        let mut model = Model::new();
        execute(&mut model, &ops);
        let vfs = SimVfs::new(rng.random());
        let engine = Engine::create(Arc::new(vfs.clone()), config()).unwrap();
        vfs.halt_after(rng.random_range(10..200));
        let mut target = common::EngineTarget::new(&engine);
        target.async_ratio = 0.5;
        let results = execute_steps(&mut target, &ops, |_, _| {});
        let sync_acked = target.sync_acked.map_or(1, Timestamp::get);
        drop(target);
        let acked = results
            .iter()
            .filter_map(|r| match r {
                OpResult::Committed(Some(ts)) => Some(ts.get()),
                _ => None,
            })
            .max()
            .unwrap_or(1);
        let unknown = results.contains(&OpResult::CommitFailed(Error::CommitOutcomeUnknown));
        let written = acked + u64::from(unknown);
        drop(engine);
        let recovered = Engine::open(Arc::new(vfs.crash(rng.random())), config()).unwrap();
        let k = recovered.visible_ts().get();
        assert!(
            sync_acked <= k && k <= written,
            "seed {s}: recovered {k}, acknowledged Sync {sync_acked}, written {written}"
        );
        runs += 1;
        lost_async += usize::from(k < acked);
        let expected = model.versions_at(ITEMS, Timestamp::new(k)).unwrap();
        assert_eq!(
            recovered.latest_versions(ITEMS).unwrap(),
            expected,
            "seed {s}: rows with their commit timestamps at the prefix {k}"
        );
        let mut txn = recovered.begin();
        let row = nexdb_model::history::RowSpec {
            category: std::sync::Arc::from("r"),
            value: None,
            payload: None,
        }
        .to_row(1_000);
        txn.insert(ITEMS, row).unwrap();
        assert_eq!(txn.commit(), Ok(Some(Timestamp::new(k + 1))));
    });
    eprintln!("{lost_async} of {runs} recoveries lost acknowledged Async commits");
    if seed::env_seed().is_none() {
        assert!(lost_async > 0, "some crash lost an Async suffix");
    }
}

fn range_config() -> HistoryConfig {
    HistoryConfig {
        gc_ratio: 0.05,
        range_ratio: 0.5,
        ..HistoryConfig::default()
    }
}

/// Phase 3, exit criterion 1.
#[test]
fn range_scans_match_model_on_10k_histories() {
    seed::for_each_seed(10_000, |s| {
        let ops = generate(s, &range_config());
        let expected = execute(&mut Model::new(), &ops);
        let engine = Engine::create(Arc::new(SimVfs::new(s)), config()).unwrap();
        let actual = execute(&mut common::EngineTarget::new(&engine), &ops);
        for (i, (a, b)) in actual.iter().zip(&expected).enumerate() {
            assert_eq!(a, b, "op {i}: {:?}", ops[i]);
        }
    });
}

/// Phase 3, exit criterion 2: pinned historical views stay exactly the model's state at their
/// timestamp, after more commits and GC.
#[test]
fn historical_reads_match_model() {
    historical_reads(config());
}

/// The same on the reference authority, which also reclaims versions once pins are released.
#[test]
fn reference_historical_reads_match_model() {
    historical_reads(reference_config());
}

fn historical_reads(cfg: EngineConfig) {
    use nexdb_core::{RowId, Value};
    let lsm = cfg.row_storage.is_lsm();
    use nexdb_model::history::{execute_steps, gen_range, key_range};
    use std::collections::{BTreeMap, BTreeSet};

    let (mut views_checked, mut views_interesting, mut histories, mut gc_after_release) =
        (0, 0, 0, 0);
    let mut multi_rowid_keys_checked = 0;
    seed::for_each_seed(1_000, |s| {
        histories += 1;
        let mut rng = ChaCha8Rng::seed_from_u64(s);
        let ops = generate(s, &range_config());
        let mut model = Model::new();
        execute(&mut model, &ops);
        let engine = Engine::create(Arc::new(SimVfs::new(s)), cfg.clone()).unwrap();
        let mut views = Vec::new();
        let mut reclaimed = false;
        execute_steps(
            &mut common::EngineTarget::new(&engine),
            &ops,
            |target, _| {
                let e = target.engine;
                if rng.random_bool(0.1) {
                    let (lo, hi) = (e.horizon().get(), e.visible_ts().get());
                    let ts = Timestamp::new(rng.random_range(lo..=hi));
                    views.push(e.read_at(ts).unwrap());
                }
                if !views.is_empty() && rng.random_bool(0.05) {
                    views.swap_remove(rng.random_range(0..views.len()));
                    reclaimed |= e.gc().versions_removed > 0;
                }
            },
        );
        gc_after_release += usize::from(reclaimed);
        engine.gc();

        // Every RowId and, per key, every RowId the key ever had, from the model's history.
        let last = model.visible_ts().get();
        let mut all_ids = BTreeSet::new();
        let mut ids_per_key: BTreeMap<i64, BTreeSet<RowId>> = BTreeMap::new();
        for ts in 1..=last {
            for (_, id, row) in model.writes_at(Timestamp::new(ts)) {
                all_ids.insert(id);
                if let Some(Value::Int64(k)) = row.as_ref().map(|r| r.values()[0].clone()) {
                    ids_per_key.entry(k).or_default().insert(id);
                }
            }
        }
        let final_state = model.scan_at(ITEMS, Timestamp::new(last)).unwrap();
        let key_space = HistoryConfig::default().key_space;
        for view in &views {
            let ts = view.snapshot().read_ts;
            let expected = model.scan_at(ITEMS, ts).unwrap();
            assert_eq!(view.scan(ITEMS).unwrap(), expected, "scan at {ts}");
            for id in &all_ids {
                let want = expected
                    .iter()
                    .find(|(r, _)| r == id)
                    .map(|(_, row)| row.clone());
                assert_eq!(view.get(ITEMS, *id).unwrap(), want, "get {id:?} at {ts}");
            }
            for k in -1..=key_space {
                let want = expected
                    .iter()
                    .find(|(_, row)| row.values()[0] == Value::Int64(k))
                    .cloned();
                assert_eq!(
                    view.get_by_pk(ITEMS, &[Value::Int64(k)]).unwrap(),
                    want,
                    "get_by_pk {k} at {ts}"
                );
                if want.is_some() && ids_per_key.get(&k).is_some_and(|ids| ids.len() > 1) {
                    multi_rowid_keys_checked += 1;
                }
            }
            for _ in 0..3 {
                let (lo, hi) = gen_range(&mut rng, key_space);
                let range = key_range(lo, hi);
                let want = model.scan_range_at(ITEMS, ts, &range).unwrap();
                assert_eq!(
                    view.scan_range(ITEMS, &range).unwrap(),
                    want,
                    "range {range:?} at {ts}"
                );
            }
            views_checked += 1;
            views_interesting += usize::from(!expected.is_empty() && expected != final_state);
        }
    });
    if seed::env_seed().is_none() {
        eprintln!(
            "views {views_checked}, interesting {views_interesting}, histories with GC after release {gc_after_release}/{histories}, multi-RowId keys {multi_rowid_keys_checked}"
        );
        assert!(
            views_interesting * 2 >= views_checked,
            "most views are non-empty and historical"
        );
        assert!(
            lsm || gc_after_release * 10 >= histories, // observed about 21 %; margin for the random master seed
            "GC reclaims after pins are released"
        );
        assert!(
            multi_rowid_keys_checked >= 100,
            "keys with several RowIds are checked"
        );
    }
}

// About 25 % of the counts observed on 2026-11-03 (Phase 11 item 6).
const REWRITES: usize = 13;
const COMPACTIONS: usize = 18_000;
const RUN_MERGES: usize = 375;

/// The projection histories' engine: small batches, so the delta log seals, merges runs and
/// rewrites (Phase 11).
fn projection_config() -> EngineConfig {
    EngineConfig {
        block_rows: 4,
        test: TestHooks {
            work_batch: 4,
            ..config().test
        },
        ..config()
    }
}

/// [`projection_config`] for the crash suites: after `halt_after` every device operation
/// fails for good, so a commit stalled on a flush that cannot succeed waits `stall_timeout`
/// (the engine waits storage I/O errors out by design, Phase 13b spec "Write stall") and fails
/// with `WriteStalled`. With the default 60 s on the real clock a history whose halt left
/// `max_frozen` frozen memtables (and the engine not poisoned) took minutes per remaining
/// commit (`NEXDB_LSM_TINY=1 NEXDB_SEED=3991809560650445925`). The short timeout leaves the
/// history unchanged: a commit after the halt is not durable either way.
fn crash_config() -> EngineConfig {
    let config = projection_config();
    EngineConfig {
        lsm: nexdb_txn::LsmConfig {
            stall_timeout: std::time::Duration::from_millis(50),
            ..config.lsm
        },
        ..config
    }
}

/// Phase 4, exit criterion 1: projection scans (column path) equal the model across maintenance,
/// compactions, rewrites, run merges and GC.
#[test]
fn projection_scans_match_model_on_10k_histories() {
    use std::sync::atomic::Ordering::Relaxed;
    let cfg = HistoryConfig {
        gc_ratio: 0.05,
        projection_ratio: 0.3,
        ..HistoryConfig::default()
    };
    let (mut column, mut fallback) = (0usize, 0usize);
    let mut totals = [0usize; 8];
    seed::for_each_seed(10_000, |s| {
        let ops = generate(s, &cfg);
        let expected = execute(&mut Model::new(), &ops);
        let engine = Engine::create(Arc::new(SimVfs::new(s)), projection_config()).unwrap();
        let mut target = common::EngineTarget::new(&engine);
        let actual = execute(&mut target, &ops);
        for (i, (a, b)) in actual.iter().zip(&expected).enumerate() {
            assert_eq!(a, b, "op {i}: {:?}", ops[i]);
        }
        column += target.column_scans;
        fallback += target.fallback_scans;
        let st = engine.projection_stats();
        let sync = engine.sync_stats();
        for (slot, v) in totals.iter_mut().zip([
            st.rewrites.load(Relaxed),
            st.compactions.load(Relaxed),
            usize::try_from(sync.run_merges.load(Relaxed)).unwrap(),
            st.merged_scans.load(Relaxed),
            st.post_compaction_scans.load(Relaxed),
            st.pruned_scans.load(Relaxed),
            st.hidden_by_tombstone.load(Relaxed),
            st.builds.load(Relaxed),
        ]) {
            *slot += v;
        }
    });
    let [
        rewrites,
        compactions,
        run_merges,
        merged,
        post_compaction,
        pruned,
        hidden,
        builds,
    ] = totals;
    eprintln!(
        "column {column}, fallback {fallback}, rewrites {rewrites}, compactions {compactions}, run merges {run_merges}, merged {merged}, post-compaction {post_compaction}, pruned {pruned}, hidden {hidden}, builds {builds}"
    );
    if seed::env_seed().is_some() {
        return;
    }
    // About 25 % of the counts observed (Phase 4 notes; Phase 11 item 6 for rewrites,
    // compactions and run merges); the column share observed was 99.8 % (93.6 % before
    // Phase 11) against the 90 % target.
    assert!(
        column * 100 >= (column + fallback) * 85,
        "column-path share {column}/{}",
        column + fallback
    );
    for (name, actual, minimum) in [
        ("rewrites", rewrites, REWRITES),
        ("finished compactions", compactions, COMPACTIONS),
        ("run merges", run_merges, RUN_MERGES),
        ("merged scans", merged, 7_000),
        ("post-compaction scans", post_compaction, 8_000),
        ("scans with pruned blocks", pruned, 3_700),
        ("segment rows hidden by tombstones", hidden, 5_000),
    ] {
        assert!(
            actual >= minimum,
            "coverage: {name} = {actual}, expected at least {minimum}"
        );
    }
}

/// Phase 11, exit criterion 1 (projections): every step of the model histories runs a forced
/// column query at a snapshot taken right after it, without waiting: once the projection is
/// attached, it is never `NotCovered` and equals the row store.
#[test]
fn fresh_snapshots_are_covered_projection() {
    use nexdb_model::history::execute_steps;
    use nexdb_txn::Lifecycle;
    let cfg = HistoryConfig {
        gc_ratio: 0.05,
        projection_ratio: 0.3,
        ..HistoryConfig::default()
    };
    let (mut checked, mut unattached) = (0usize, 0usize);
    seed::for_each_seed(1_000, |s| {
        let ops = generate(s, &cfg);
        let engine = Engine::create(Arc::new(SimVfs::new(s)), projection_config()).unwrap();
        let p = common::ITEMS_PROJECTION;
        let mut attached = false;
        let filter = nexdb_core::ValueRange {
            column: nexdb_core::ColumnId::new(2),
            lower: std::ops::Bound::Included(nexdb_core::Value::float(3.0)),
            upper: std::ops::Bound::Unbounded,
        };
        execute_steps(
            &mut common::EngineTarget::new(&engine),
            &ops,
            |target, i| {
                let e = target.engine;
                if e.projection_lifecycle(p) != Some(Lifecycle::Attached) {
                    // Panic-free histories: once attached, a projection stays attached (code
                    // review of items 6 and 7, finding 6); only steps before its first attach
                    // are skipped.
                    assert!(!attached, "op {i}: the projection left Attached, seed {s}");
                    unattached += 1;
                    return;
                }
                attached = true;
                let view = e.begin_read_only();
                let column = view
                    .scan_projection(p, None)
                    .unwrap_or_else(|err| panic!("op {i}: {err:?}"));
                assert_eq!(column, view.scan_projected(p, None).unwrap(), "op {i}");
                checked += 1;
                assert_eq!(
                    view.scan_projection(p, Some(&filter)).unwrap(),
                    view.scan_projected(p, Some(&filter)).unwrap(),
                    "op {i}"
                );
            },
        );
    });
    eprintln!("fresh snapshots checked {checked}, steps before attach {unattached}");
    if seed::env_seed().is_none() {
        assert!(checked >= 100_000, "fresh snapshots checked: {checked}");
    }
}

/// Phase 4, exit criterion 5: projection DDL is durable; after a crash the projection is rebuilt
/// and answers exactly the model's state at the recovered timestamp.
#[test]
fn projections_rebuild_after_crash() {
    let mut checked = 0;
    seed::for_each_seed(300, |s| {
        let mut rng = ChaCha8Rng::seed_from_u64(s);
        let cfg = HistoryConfig {
            projection_ratio: 0.3,
            ..HistoryConfig::default()
        };
        let ops = generate(s, &cfg);
        let mut model = Model::new();
        execute(&mut model, &ops);
        let vfs = SimVfs::new(rng.random());
        let config = crash_config();
        let engine = Engine::create(Arc::new(vfs.clone()), config.clone()).unwrap();
        vfs.halt_after(rng.random_range(20..200));
        execute(&mut common::EngineTarget::new(&engine), &ops);
        drop(engine);
        let recovered = Engine::open(Arc::new(vfs.crash(rng.random())), config).unwrap();
        let k = recovered.visible_ts();
        let p = common::ITEMS_PROJECTION;
        if recovered.begin().projection("items_p").is_none() {
            return; // the halt came before the projection DDL was durable
        }
        assert!(recovered.wait_for_coverage(p, k, std::time::Duration::from_secs(1)));
        let expected: Vec<_> = model
            .scan_at(ITEMS, k)
            .unwrap()
            .into_iter()
            .map(|(id, row)| (id, row.values()[..3].to_vec()))
            .collect();
        assert_eq!(
            recovered.begin().scan_projection(p, None).unwrap().rows(),
            expected,
            "at {k}"
        );
        checked += 1;
    });
    if seed::env_seed().is_none() {
        assert!(
            checked >= 200,
            "most crashes leave a durable projection to rebuild: {checked}"
        );
    }
}

/// Phase 14 (item 6, reopen steps in the model suites): histories using the projection and
/// the index, with maintenance and plain or flushing checkpoints at random steps, crash at a
/// random operation; the reopen loads every representation whose entry is persisted (never
/// falling back for a file check, a replay panic or a settle read error) and the loaded
/// projection and index answer the model's state at the recovered timestamp at once.
#[test]
fn representations_load_after_crash() {
    use nexdb_log::manifest::RepKey;
    let (mut loaded, mut checked) = (0usize, 0usize);
    seed::for_each_seed(150, |s| {
        let mut rng = ChaCha8Rng::seed_from_u64(s);
        let cfg = HistoryConfig {
            projection_ratio: 0.5,
            index_ratio: 0.5,
            ..HistoryConfig::default()
        };
        let ops = generate(s, &cfg);
        let mut model = Model::new();
        execute(&mut model, &ops);
        let vfs = SimVfs::new(rng.random());
        let config = crash_config();
        let engine = Engine::create(Arc::new(vfs.clone()), config.clone()).unwrap();
        vfs.halt_after(rng.random_range(100..600));
        let mut points = ChaCha8Rng::seed_from_u64(s ^ 0x5eed);
        execute_steps(
            &mut common::EngineTarget::new(&engine),
            &ops,
            |target, _| {
                if points.random_bool(0.05) {
                    let e = target.engine;
                    e.maintain();
                    // Errors after the halt are expected (the crash below).
                    let _ = if points.random_bool(0.5) {
                        e.checkpoint_flushing()
                    } else {
                        e.checkpoint()
                    };
                }
            },
        );
        drop(engine);
        let recovered = Engine::open(Arc::new(vfs.crash(rng.random())), config).unwrap();
        let r = recovered.recovery_report().clone();
        for (key, why) in &r.derived_rebuilt {
            assert!(
                why == "rebuild-required" || why == "created in the tail",
                "seed {s}: {key:?} rebuilt: {why}"
            );
        }
        loaded += r.derived_loaded.len();
        let k = recovered.visible_ts();
        let p = common::ITEMS_PROJECTION;
        let i = common::ITEMS_INDEX;
        let tx = recovered.begin_read_only();
        if r.derived_loaded.contains(&RepKey::Projection(p)) {
            let expected: Vec<_> = model
                .scan_at(ITEMS, k)
                .unwrap()
                .into_iter()
                .map(|(id, row)| (id, row.values()[..3].to_vec()))
                .collect();
            assert_eq!(
                tx.scan_projection(p, None).unwrap().rows(),
                expected,
                "seed {s} at {k}"
            );
            checked += 1;
        }
        if r.derived_loaded.contains(&RepKey::Index(i)) {
            for category in nexdb_model::history::CATEGORIES {
                let v = nexdb_core::Value::Text(Arc::from(category));
                let expected: Vec<_> = model
                    .scan_at(ITEMS, k)
                    .unwrap()
                    .into_iter()
                    .filter(|(_, row)| row.values()[1] == v)
                    .collect();
                assert_eq!(tx.index_lookup(i, &v).unwrap(), expected, "seed {s} at {k}");
            }
            checked += 1;
        }
    });
    eprintln!("representations loaded {loaded}, checked {checked}");
    if seed::env_seed().is_none() {
        assert!(checked >= 50, "loaded representations checked: {checked}");
    }
}

/// Phase 11 exit criterion 1 (index): after every step of the model histories, a forced index
/// lookup per category and the facet counts at a fresh `begin_read_only()` snapshot succeed
/// without waiting whenever the index is `Attached`, and equal the model at that snapshot.
#[test]
fn fresh_snapshots_are_covered_index() {
    use nexdb_core::Value;
    use nexdb_model::history::{CATEGORIES, execute_steps};
    use nexdb_txn::SyncLifecycle;

    let cfg = HistoryConfig {
        gc_ratio: 0.05,
        index_ratio: 0.3,
        ..HistoryConfig::default()
    };
    let (mut checked, mut unattached, mut rebuilding) = (0usize, 0usize, 0usize);
    seed::for_each_seed(1_000, |s| {
        let ops = generate(s, &cfg);
        let mut model = Model::new();
        execute(&mut model, &ops);
        let engine = Engine::create(Arc::new(SimVfs::new(s)), config()).unwrap();
        // Attached once, and whether a `RebuildIndex` since the last attached step explains
        // a step that is not attached.
        let (mut attached, mut rebuild_requested) = (false, false);
        execute_steps(
            &mut common::EngineTarget::new(&engine),
            &ops,
            |target, i| {
                let e = target.engine;
                if matches!(ops[i], nexdb_model::history::Op::RebuildIndex) {
                    rebuild_requested = true;
                }
                if e.index_lifecycle(common::ITEMS_INDEX) != Some(SyncLifecycle::Attached) {
                    // Panic-free histories: once attached, the index leaves `Attached` only
                    // after a rebuild request (code review of items 6 and 7, finding 6).
                    if attached {
                        assert!(
                            rebuild_requested,
                            "op {i}: the index left Attached without a rebuild request, seed {s}"
                        );
                        rebuilding += 1;
                    } else {
                        unattached += 1;
                    }
                    return;
                }
                attached = true;
                rebuild_requested = false;
                let tx = e.begin_read_only();
                let ts = tx.snapshot().read_ts;
                let rows = model.scan_at(ITEMS, ts).unwrap();
                for cat in CATEGORIES {
                    let v = Value::text(cat);
                    let expected: Vec<_> = rows
                        .iter()
                        .filter(|(_, row)| row.values()[1] == v)
                        .cloned()
                        .collect();
                    assert_eq!(
                        tx.index_lookup(common::ITEMS_INDEX, &v).unwrap(),
                        expected,
                        "{cat} at {ts}, seed {s}"
                    );
                }
                let mut facets: std::collections::BTreeMap<Value, usize> = Default::default();
                for (_, row) in &rows {
                    *facets.entry(row.values()[1].clone()).or_default() += 1;
                }
                assert_eq!(
                    tx.facet_counts(common::ITEMS_INDEX).unwrap(),
                    facets.into_iter().collect::<Vec<_>>(),
                    "facets at {ts}, seed {s}"
                );
                checked += 1;
            },
        );
    });
    eprintln!(
        "fresh snapshots checked {checked}, steps before attach {unattached}, during a requested rebuild {rebuilding}"
    );
    if seed::env_seed().is_none() {
        assert!(checked >= 100_000, "fresh snapshots checked: {checked}");
    }
}

/// Phase 13b item 6 (exit criterion 1's engine part, review 13b-2.10): an LSM engine with
/// tiny settings (memtable 4 KiB, run target 8 KiB, L0 trigger 2) and random storage work
/// between operations (`maintain_storage`, freezes) returns exactly what a reference engine
/// fed the same history returns, for every operation (results, errors, `RowId`s), with range
/// scans and GC; both equal the model.
#[test]
fn lsm_engine_matches_the_reference_engine_on_identical_histories() {
    lsm_matches_reference(150, true);
}

/// Agent code review of item 6 (finding 5): the same with the block cache disabled, so every
/// block read reaches the `Vfs` and `CheckedVfs` would flag any read inside the commit section.
#[test]
fn lsm_engine_matches_the_reference_engine_without_the_block_cache() {
    lsm_matches_reference(40, false);
}

/// Phase 15 exit criterion 2 (and a fix of the 13b test, whose "reference" engine was built
/// from the LSM `config()`): on identical histories the reference, LSM and column-primary
/// engines answer every step alike, with random storage steps on both LSM engines.
fn lsm_matches_reference(seeds: usize, block_cache: bool) {
    use nexdb_model::history::execute_steps;
    use nexdb_txn::{LsmConfig, RowStorage};
    let lsm_config = |row_storage| EngineConfig {
        row_storage,
        lsm: LsmConfig {
            memory_budget: 1 << 20,
            block_bytes: 512,
            run_target_bytes: 8 << 10,
            level_base_bytes: 16 << 10,
            l0_trigger: 2,
            memtable_bytes: Some(4 << 10),
            block_cache,
            ..LsmConfig::default()
        },
        test: TestHooks {
            work_batch: 5,
            ..config().test
        },
        ..config()
    };
    let history = HistoryConfig {
        transactions: 200,
        ..range_config()
    };
    let mut kinds = (0, 0);
    seed::for_each_seed(seeds, |s| {
        let ops = generate(s, &history);
        let expected = execute(&mut Model::new(), &ops);
        let reference = Engine::create(Arc::new(SimVfs::new(s)), reference_config()).unwrap();
        let by_reference = execute(&mut common::EngineTarget::new(&reference), &ops);
        let run = |storage| {
            let engine = Engine::create(Arc::new(SimVfs::new(s)), lsm_config(storage)).unwrap();
            let rng = std::cell::RefCell::new(ChaCha8Rng::seed_from_u64(s));
            let out = execute_steps(&mut common::EngineTarget::new(&engine), &ops, |t, _| {
                let mut rng = rng.borrow_mut();
                match rng.random_range(0..10) {
                    0 => {
                        t.engine.maintain_storage();
                    }
                    1 => {
                        let _ = t.engine.lsm_freeze(ITEMS).unwrap();
                    }
                    _ => {}
                }
            });
            let stats = engine.lsm_stats();
            (out, stats.flushes, stats.compactions)
        };
        let (by_lsm, f1, c1) = run(RowStorage::Lsm);
        let (by_column, f2, c2) = run(RowStorage::Column);
        for (i, (((l, c), r), m)) in by_lsm
            .iter()
            .zip(&by_column)
            .zip(&by_reference)
            .zip(&expected)
            .enumerate()
        {
            assert_eq!(l, r, "seed {s} op {i}: LSM vs reference: {:?}", ops[i]);
            assert_eq!(c, r, "seed {s} op {i}: column vs reference: {:?}", ops[i]);
            assert_eq!(r, m, "seed {s} op {i}: reference vs model: {:?}", ops[i]);
        }
        kinds.0 += f1.min(f2);
        kinds.1 += c1.min(c2);
    });
    assert!(
        kinds.0 > seeds as u64 && kinds.1 > seeds as u64 / 15,
        "storage work ran: {kinds:?}"
    );
}

/// Phase 23 item 10 (exit 9): histories with ordered-index DDL (`CreateOrdered` waiting for
/// the build, `DropOrdered`, `DropItemsProjection`), index reads (entries and rows, equality
/// prefixes, bounds and limits) and `GetByUnique` on the unique nullable `Float64`
/// `items(value)`, the composite `items(category, value)`, `lines(day, sku)` (`Date`, `Text`)
/// and the unique nullable `codes(n)`, interleaved with writes that hit `UniqueViolation`
/// and index-key write conflicts, equal the model on reference, LSM and column tables; half
/// of the histories also run projections, the bitmap index and `items` DDL.
#[test]
fn ordered_index_histories_match_the_model_on_every_storage() {
    use nexdb_model::history::Op;
    let plain = HistoryConfig {
        gc_ratio: 0.05,
        range_ratio: 0.2,
        lines_ratio: 0.3,
        ordered_ratio: 0.3,
        ..HistoryConfig::default()
    };
    let mixed = HistoryConfig {
        projection_ratio: 0.2,
        index_ratio: 0.1,
        ddl_ratio: 0.02,
        ..plain.clone()
    };
    let mut seen = std::collections::BTreeMap::<(String, &str), usize>::new();
    for (cfg, n) in [
        (reference_config(), 300),
        (projection_config(), 300),
        (
            EngineConfig {
                row_storage: nexdb_txn::RowStorage::Column,
                ..projection_config()
            },
            300,
        ),
    ] {
        // Phase 24b (code review of items 5–6): the coverage below is counted over a fixed seed
        // set, so it holds on every run (random seeds once saw `(Column, "index key
        // conflict")` 3 times); review of items 7–8 (L5): then a tenth as many random seeds,
        // checked against the model but not counted. With `NEXDB_SEED` only that seed runs,
        // without the coverage assertion.
        let fixed = seed::fixed_seeds(n, ORDERED_COVERAGE_MASTER);
        let seeds = match seed::env_seed() {
            Some(s) => vec![s],
            None => fixed
                .iter()
                .copied()
                .chain(seed::history_seeds(n / 10))
                .collect(),
        };
        let counted: std::collections::BTreeSet<u64> = fixed.into_iter().collect();
        seed::for_seeds(seeds, |s| {
            let history = if s % 2 == 0 { &mixed } else { &plain };
            let ops = generate(s, history);
            let expected = execute(&mut Model::new(), &ops);
            let engine = Engine::create(Arc::new(SimVfs::new(s)), cfg.clone()).unwrap();
            let actual = execute(&mut common::EngineTarget::new(&engine), &ops);
            for (i, (a, b)) in actual.iter().zip(&expected).enumerate() {
                if a != b {
                    for (j, o) in ops[..=i].iter().enumerate() {
                        eprintln!("{j}: {o:?} -> {:?}", expected[j]);
                    }
                }
                assert_eq!(a, b, "{:?} seed {s} op {i}: {:?}", cfg.row_storage, ops[i]);
                let kind = match (&ops[i], b) {
                    (Op::CreateOrdered { .. }, OpResult::Altered) => "create",
                    (Op::CreateOrdered { .. }, OpResult::Failed(Error::UniqueViolation { .. })) => {
                        "unique build failed"
                    }
                    (Op::DropOrdered { .. }, OpResult::Altered) => "drop",
                    (Op::DropItemsProjection, OpResult::Altered) => "drop projection",
                    (Op::IndexRead { rows: false, .. }, OpResult::Entries(e)) if e.len() > 1 => {
                        "entries"
                    }
                    (Op::IndexRead { rows: true, .. }, OpResult::Rows(r)) if r.len() > 1 => "rows",
                    (Op::IndexRead { .. }, OpResult::Failed(Error::NotCovered { .. })) => {
                        "read of a dropped index"
                    }
                    (Op::GetByUnique { .. }, OpResult::Row(Some(_))) => "unique hit",
                    (Op::IndexRead { .. }, OpResult::Failed(Error::NullViolation { .. })) => {
                        "NULL in an index read's bounds"
                    }
                    (_, OpResult::Failed(Error::UniqueViolation { .. })) => "unique violation",
                    (
                        _,
                        OpResult::CommitFailed(Error::WriteConflict {
                            target: nexdb_core::ConflictTarget::IndexKey { .. },
                            ..
                        }),
                    ) => "index key conflict",
                    _ => continue,
                };
                if counted.contains(&s) {
                    *seen
                        .entry((format!("{:?}", cfg.row_storage), kind))
                        .or_default() += 1;
                }
            }
        });
    }
    eprintln!("{seen:#?}");
    if seed::env_seed().is_none() {
        assert_eq!(
            seen.len(),
            3 * 11,
            "every kind on every storage over the fixed set (master {ORDERED_COVERAGE_MASTER:#x}): {seen:?}"
        );
        assert!(
            seen.values().all(|n| *n >= 5),
            "each kind at least 5 times over the fixed set (master {ORDERED_COVERAGE_MASTER:#x}): {seen:?}"
        );
    }
}

/// The master seed of `ordered_index_histories_match_the_model_on_every_storage`'s fixed set
/// (Phase 24b, code review of items 5–6). Any constant whose set covers every kind at least 5
/// times on every storage; this one's lowest is 15 (`"index key conflict"` on each storage,
/// observed 2026-11-19).
const ORDERED_COVERAGE_MASTER: u64 = 0x24b;
