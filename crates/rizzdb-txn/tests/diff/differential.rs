//! Exit criteria 1, 4 and 5: the engine equals the model on generated histories (with GC), and
//! recovers after a crash to a model state between the last acknowledged and last written commit.

#![allow(clippy::unwrap_used)]

use crate::common;

use std::sync::Arc;

use rand::{RngExt, SeedableRng};
use rand_chacha::ChaCha8Rng;
use rizzdb_core::{Error, TableId, Timestamp};
use rizzdb_log::{DurableConfig, SimVfs};
use rizzdb_model::history::{HistoryConfig, OpResult, execute, execute_steps, generate};
use rizzdb_model::{Model, seed};
use rizzdb_txn::{Engine, EngineConfig, TestHooks};

const ITEMS: TableId = TableId::ZERO;

/// The suites' engine: LSM tables with tiny settings (memtable
/// 4 KiB, run target 16 KiB, L0 trigger 2), so every history freezes, flushes and compacts;
/// `EngineTarget` runs `maintain_storage()` after random commits; streams of 3-row batches.
fn config() -> EngineConfig {
    let mut cfg = EngineConfig {
        durable: DurableConfig {
            segment_size: 4096,
            phase_probe: None,
            ..DurableConfig::default()
        },
        row_storage: rizzdb_txn::RowStorage::Lsm,
        lsm: rizzdb_txn::LsmConfig::tiny(),
        // Batch streams of a few rows, so every scan the target streams
        // spans several batches and carry-overs.
        stream_batch_rows: 3,
        maintenance: rizzdb_txn::Maintenance::Manual,
        ..EngineConfig::default()
    };
    cfg.test.skip_dml_row_locks = true;
    cfg
}

/// [`config`] for suites that halt `vfs`: [`rizzdb_txn::testing::SimHaltClock`] advances
/// simulated time past the full `60 s` `stall_timeout` without real-time sleep once the device
/// halts (`ADR-0011`).
fn halted_config(vfs: &SimVfs) -> EngineConfig {
    EngineConfig {
        clock: rizzdb_txn::testing::SimHaltClock::new(vfs.clone()),
        ..config()
    }
}

/// The reference authority (the oracle): suites that assert its physical GC effects.
fn reference_config() -> EngineConfig {
    EngineConfig {
        row_storage: rizzdb_txn::RowStorage::Reference,
        ..config()
    }
}

/// Column-primary tables with the same tiny settings (column blocks of 16 entries or
/// 1 KiB), so every history writes multi-block column runs.
fn column_config() -> EngineConfig {
    EngineConfig {
        row_storage: rizzdb_txn::RowStorage::Column,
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

/// The same with column-primary tables.
#[test]
fn column_engine_matches_model_on_3k_histories() {
    engine_matches_model(3_000, column_config());
}

/// Histories with `ADD`, `RENAME` and `DROP COLUMN` of `items`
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
                .filter(|o| matches!(o, rizzdb_model::history::Op::AlterItems { .. }))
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
                        rizzdb_model::history::OpResult::CommitFailed(Error::SchemaChanged { .. })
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

/// Batched point reads (`Txn::get_many`, `get_many_columns`: live,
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
                .filter(|o| matches!(o, rizzdb_model::history::Op::GetMany { .. }))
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

/// Histories with filtered facet counts (`Op::FacetCounts`:
/// filters, disjunctive selections, several indexes on `lines`, own writes of the open
/// transaction) and bitmap scans (`Op::BitmapQuery`) over `items(category)`, `lines(sku)` and
/// `lines(day)`, mixed with `lines` and `items` writes, patches, GC, index rebuilds and (in a
/// third of the histories) `items` DDL, equal the model, which counts its own rows with the
/// disjunctive rule, on reference, LSM and column tables. Requests with no counted column
/// check `matched`. Also exercises the `lines` facet index (`sku` and four
/// banded positions of four types), created and dropped by the history, read by band
/// numbers; the model bands its own rows. The kinds are counted over a fixed seed set.
#[test]
fn facet_histories_match_the_model_on_every_storage() {
    // About a quarter of three local runs' smallest counts (50 and 584).
    const LINES_AFTER_REBUILD: usize = 140;
    use rizzdb_model::history::{FacetTable, Op};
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
    // The kinds below are counted over a fixed seed set (deterministic),
    // then a tenth as many random seeds are checked, not counted.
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
                    // The `lines` facet index's DDL and reads.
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
                        OpResult::Failed(Error::NotCovered(_)),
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
            rebuilds > 0 && after_rebuild >= LINES_AFTER_REBUILD,
            "one index dirty {one_dirty}, rebuilds {rebuilds}, reads after a rebuild {after_rebuild}"
        );
    }
}

/// The master seed of `facet_histories_match_the_model_on_every_storage`'s fixed coverage set.
const FACET_COVERAGE_MASTER: u64 = 0x24b9;

/// Histories with the `lines` table (composite key `(order_id,
/// line)`, `Decimal(12, 2)`, `Date`, nullable `Timestamp`): inserts, full updates, deletes,
/// `update_columns` patches of `lines` and `items`, point reads by the composite key, one-order
/// prefix ranges and ranges with one- or two-component bounds, equal the model (whose ranges
/// are on value tuples, independent of the key encoding) on reference, LSM and column tables;
/// a third of the histories also alter `items` (then without `items` patches).
#[test]
fn lines_histories_match_the_model_on_every_storage() {
    use rizzdb_model::history::Op;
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
    // The kinds are counted over a fixed set of
    // 300 histories per storage, the same on every run, so the bound below is checked once
    // for that set and cannot fail by the draw of a run's master seed; the random histories
    // of `history_seeds` still run the differential. With `RIZZDB_SEED` only that history runs.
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

/// The master seed of `lines_histories_match_the_model_on_every_storage`'s
/// fixed coverage set (arbitrary constant).
const COVERAGE_MASTER: u64 = 0x24;

/// Code review of item 11, M2: insert-only histories with `lines_ratio` (the append-only
/// columnar test authority's histories) draw only inserts and reads of `lines` and `codes`, no
/// deletes, updates or patches, and equal the model on the reference and LSM storages.
#[test]
fn insert_only_lines_histories_write_only_inserts() {
    use rizzdb_model::history::Op;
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
        let engine = Engine::create(Arc::new(vfs.clone()), halted_config(&vfs)).unwrap();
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
                OpResult::Failed(Error::Io(_)) | OpResult::CommitFailed(Error::Io(_))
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
        let row = rizzdb_model::history::RowSpec {
            category: std::sync::Arc::from("r"),
            value: None,
            payload: None,
        }
        .to_row(1_000);
        txn.insert(ITEMS, row).unwrap();
        assert_eq!(txn.commit(), Ok(Some(Timestamp::new(k + 1))));
    });
}

/// Durability modes against the model: histories whose commits are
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
        let engine = Engine::create(Arc::new(vfs.clone()), halted_config(&vfs)).unwrap();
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
        let row = rizzdb_model::history::RowSpec {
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

/// Range scans equal the model across 10k generated histories.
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

/// Pinned historical views stay exactly the model's state at their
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
    use rizzdb_core::{RowId, Value};
    let lsm = cfg.row_storage.is_lsm();
    use rizzdb_model::history::{execute_steps, gen_range, key_range};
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

/// The index histories' engine: small batches.
fn small_batch_config() -> EngineConfig {
    EngineConfig {
        test: TestHooks {
            work_batch: 4,
            ..config().test
        },
        ..config()
    }
}

/// [`small_batch_config`] for the crash suites: uses [`rizzdb_txn::testing::SimHaltClock`] so a
/// commit stalled on a halted device advances simulated time through the full `60 s`
/// `stall_timeout` without real-time sleep (`ADR-0011`).
fn crash_config(vfs: &SimVfs) -> EngineConfig {
    EngineConfig {
        clock: rizzdb_txn::testing::SimHaltClock::new(vfs.clone()),
        ..small_batch_config()
    }
}

/// Index DDL is durable; after a crash the index is rebuilt and answers exactly the model's
/// state at the
/// recovered timestamp.
#[test]
fn indexes_rebuild_after_crash() {
    let mut checked = 0;
    seed::for_each_seed(300, |s| {
        let mut rng = ChaCha8Rng::seed_from_u64(s);
        let cfg = HistoryConfig {
            index_ratio: 0.3,
            ..HistoryConfig::default()
        };
        let ops = generate(s, &cfg);
        let mut model = Model::new();
        execute(&mut model, &ops);
        let vfs = SimVfs::new(rng.random());
        let engine = Engine::create(Arc::new(vfs.clone()), crash_config(&vfs)).unwrap();
        vfs.halt_after(rng.random_range(20..200));
        execute(&mut common::EngineTarget::new(&engine), &ops);
        drop(engine);
        let recovered =
            Engine::open(Arc::new(vfs.crash(rng.random())), small_batch_config()).unwrap();
        let k = recovered.visible_ts();
        let i = common::ITEMS_INDEX;
        if recovered
            .begin()
            .index("public", "items_category")
            .is_none()
        {
            return; // the halt came before the index DDL was durable
        }
        assert!(recovered.wait_for_index(i, k, std::time::Duration::from_secs(1)));
        let tx = recovered.begin_read_only();
        for category in rizzdb_model::history::CATEGORIES {
            let v = rizzdb_core::Value::Text(Arc::from(category));
            let expected: Vec<_> = model
                .scan_at(ITEMS, k)
                .unwrap()
                .into_iter()
                .filter(|(_, row)| row.values()[1] == v)
                .collect();
            assert_eq!(tx.index_lookup(i, &v).unwrap(), expected, "at {k}");
        }
        checked += 1;
    });
    if seed::env_seed().is_none() {
        assert!(
            checked >= 200,
            "most crashes leave a durable index to rebuild: {checked}"
        );
    }
}

/// Histories using the `items` index and a second bitmap index on `items.id` created by the
/// history's first op (so a checkpoint decides two representations of one table), with maintenance and
/// plain or flushing checkpoints at random steps, crash at a random operation; the reopen loads
/// every representation whose entry is persisted (never falling back for a file check, a replay
/// panic or a settle read error) and each loaded index answers the model's state at the
/// recovered timestamp at once.
#[test]
fn representations_load_after_crash() {
    use rizzdb_log::manifest::RepKey;
    let (mut loaded, mut checked, mut both) = (0usize, 0usize, 0usize);
    seed::for_each_seed(150, |s| {
        let mut rng = ChaCha8Rng::seed_from_u64(s);
        let cfg = HistoryConfig {
            index_ratio: 0.5,
            id_index: true,
            ..HistoryConfig::default()
        };
        let ops = generate(s, &cfg);
        let mut model = Model::new();
        execute(&mut model, &ops);
        let vfs = SimVfs::new(rng.random());
        let engine = Engine::create(Arc::new(vfs.clone()), crash_config(&vfs)).unwrap();
        vfs.halt_after(rng.random_range(100..600));
        let mut points = ChaCha8Rng::seed_from_u64(s ^ 0x5eed);
        execute_steps(
            &mut common::EngineTarget::new(&engine),
            &ops,
            |target, _| {
                let e = target.engine;
                if points.random_bool(0.05) {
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
        let recovered =
            Engine::open(Arc::new(vfs.crash(rng.random())), small_batch_config()).unwrap();
        let r = recovered.recovery_report().clone();
        for (key, why) in &r.derived_rebuilt {
            assert!(
                why == "rebuild-required" || why == "created in the tail",
                "seed {s}: {key:?} rebuilt: {why}"
            );
        }
        loaded += r.derived_loaded.len();
        let k = recovered.visible_ts();
        let tx = recovered.begin_read_only();
        // By name: a history that never uses the category index does not create it, and the
        // `id` index then has the first id.
        let i = tx
            .index("public", "items_category")
            .filter(|i| r.derived_loaded.contains(&RepKey::Index(*i)));
        if let Some(j) = tx
            .index("public", common::ITEMS_ID_INDEX)
            .filter(|j| r.derived_loaded.contains(&RepKey::Index(*j)))
        {
            // Every key of the model's `items` and one above (bitmap indexes need a NOT NULL
            // column: `id` in place of the projection's columns).
            let rows = model.scan_at(ITEMS, k).unwrap();
            let id = |row: &rizzdb_core::Row| match row.values()[0] {
                rizzdb_core::Value::Int64(id) => id,
                ref v => panic!("items id {v:?}"),
            };
            let top = rows.iter().map(|(_, row)| id(row)).max().unwrap_or(0);
            for key in 0..=top + 1 {
                let expected: Vec<_> = rows
                    .iter()
                    .filter(|(_, row)| id(row) == key)
                    .cloned()
                    .collect();
                let v = rizzdb_core::Value::Int64(key);
                assert_eq!(tx.index_lookup(j, &v).unwrap(), expected, "seed {s} at {k}");
            }
            both += usize::from(i.is_some());
            checked += 1;
        }
        if let Some(i) = i {
            for category in rizzdb_model::history::CATEGORIES {
                let v = rizzdb_core::Value::Text(Arc::from(category));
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
    eprintln!("representations loaded {loaded}, checked {checked}, both loaded {both}");
    if seed::env_seed().is_none() {
        // 300 and 150 locally on every storage.
        assert!(checked >= 200, "loaded representations checked: {checked}");
        assert!(both >= 100, "both indexes loaded: {both}");
    }
}

/// After every step of the model histories, a forced index
/// lookup per category and the facet counts at a fresh `begin_read_only()` snapshot succeed
/// without waiting whenever the index is `Attached`, and equal the model at that snapshot.
#[test]
fn fresh_snapshots_are_covered_index() {
    use rizzdb_core::Value;
    use rizzdb_model::history::{CATEGORIES, execute_steps};
    use rizzdb_txn::SyncLifecycle;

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
                if matches!(ops[i], rizzdb_model::history::Op::RebuildIndex) {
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

/// An LSM engine with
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

/// On identical histories the reference, LSM and column-primary
/// engines answer every step alike, with random storage steps on both LSM engines.
fn lsm_matches_reference(seeds: usize, block_cache: bool) {
    use rizzdb_model::history::execute_steps;
    use rizzdb_txn::{LsmConfig, RowStorage};
    let lsm_config = |row_storage| EngineConfig {
        row_storage,
        lsm: LsmConfig {
            memory_budget: 1 << 20,
            block_bytes: 512,
            run_target_bytes: 8 << 10,
            level_base_bytes: 16 << 10,
            l0_trigger: 2,
            block_cache,
            ..LsmConfig::default()
        }
        .with_memtable_bytes(4 << 10),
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

/// Histories with ordered-index DDL (`CreateOrdered` waiting for
/// the build, `DropOrdered`), index reads (entries and rows, equality
/// prefixes, bounds and limits) and `GetByUnique` on the unique nullable `Float64`
/// `items(value)`, the composite `items(category, value)`, `lines(day, sku)` (`Date`, `Text`)
/// and the unique nullable `codes(n)`, interleaved with writes that hit `UniqueViolation`
/// and index-key write conflicts, equal the model on reference, LSM and column tables; half
/// of the histories also run the bitmap index and `items` DDL.
#[test]
fn ordered_index_histories_match_the_model_on_every_storage() {
    use rizzdb_model::history::Op;
    let plain = HistoryConfig {
        gc_ratio: 0.05,
        range_ratio: 0.2,
        lines_ratio: 0.3,
        ordered_ratio: 0.3,
        ..HistoryConfig::default()
    };
    let mixed = HistoryConfig {
        index_ratio: 0.1,
        ddl_ratio: 0.02,
        ..plain.clone()
    };
    let mut seen = std::collections::BTreeMap::<(String, &str), usize>::new();
    for (cfg, n) in [
        (reference_config(), 300),
        (small_batch_config(), 300),
        (
            EngineConfig {
                row_storage: rizzdb_txn::RowStorage::Column,
                ..small_batch_config()
            },
            300,
        ),
    ] {
        // The coverage below is counted over a fixed seed set, so it holds on every run (random
        // seeds once saw `(Column, "index key conflict")` 3 times); then a tenth as many random
        // seeds are checked against the model but not counted. With `RIZZDB_SEED` only that seed
        // runs, without the coverage assertion.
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
                    (Op::IndexRead { rows: false, .. }, OpResult::Entries(e)) if e.len() > 1 => {
                        "entries"
                    }
                    (Op::IndexRead { rows: true, .. }, OpResult::Rows(r)) if r.len() > 1 => "rows",
                    (Op::IndexRead { .. }, OpResult::Failed(Error::NotCovered(_))) => {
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
                            target: rizzdb_core::ConflictTarget::IndexKey { .. },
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
            3 * 10,
            "every kind on every storage over the fixed set (master {ORDERED_COVERAGE_MASTER:#x}): {seen:?}"
        );
        assert!(
            seen.values().all(|n| *n >= 5),
            "each kind at least 5 times over the fixed set (master {ORDERED_COVERAGE_MASTER:#x}): {seen:?}"
        );
    }
}

/// The master seed of `ordered_index_histories_match_the_model_on_every_storage`'s fixed set.
/// Any constant whose set covers every kind at least 5 times on every storage; this one's
/// lowest is 15 (`"index key conflict"` on each storage).
const ORDERED_COVERAGE_MASTER: u64 = 0x24b;

/// Multi-seed differential + crash-recovery sweep covering `BulkLoad`, `FtsIndex`,
/// `JsonBitmapIndex`, `JsonShredded`, dynamic `CREATE`/`DROP`/`TRUNCATE`/`ALTER TABLE`, and
/// ordered + bitmap indexes across `Reference`, `Lsm`, and `Column` storage (`ADR-0020`,
/// `docs/internals/indexes-and-segments.md`, `docs/internals/indexes-and-segments.md`, `docs/internals/storage-and-wal.md`).
#[test]
fn extended_stratum_b_histories_and_crash_recovery() {
    use rizzdb_model::history::Op;

    let base_hcfg = HistoryConfig {
        transactions: 55,
        max_open: 4,
        gc_ratio: 0.04,
        range_ratio: 0.25,
        index_ratio: 0.2,
        ddl_ratio: 0.04,
        get_many_ratio: 0.2,
        lines_ratio: 0.25,
        ordered_ratio: 0.2,
        facet_ratio: 0.2,
        json_shredded: true,
        fts_ratio: 0.5,
        json_bitmap_ratio: 0.5,
        extra_table_ratio: 0.25,
        ..HistoryConfig::default()
    };
    // Even seeds omit bitmap indexes (`manifest.derived` stays empty) so `Op::BulkLoadExtra` on a
    // fresh or truncated `EXTRA` table exercises direct-run WAL-bypass `Engine::bulk_load` on
    // `Lsm` and `Column` rather than falling back to `bulk_load_batched` (`docs/internals/storage-and-wal.md`).
    let direct_bulk_hcfg = HistoryConfig {
        index_ratio: 0.0,
        facet_ratio: 0.0,
        ..base_hcfg.clone()
    };

    let (mut fts_total, mut jbm_total, mut bulk_total, mut direct_bulk_loads, mut crashes_checked) =
        (0, 0, 0, 0usize, 0usize);
    for mut cfg in [reference_config(), config(), column_config()] {
        let is_lsm_family = cfg.row_storage != rizzdb_txn::RowStorage::Reference;
        if cfg.row_storage == rizzdb_txn::RowStorage::Column {
            common::small_column_blocks(&mut cfg);
        }
        let mut seed_idx = 0usize;
        seed::for_each_seed(24, |s| {
            seed_idx += 1;
            let hcfg = if seed_idx.is_multiple_of(2) {
                &direct_bulk_hcfg
            } else {
                &base_hcfg
            };
            let ops = generate(s, hcfg);
            let mut model = Model::new();
            let expected = execute(&mut model, &ops);
            model.check_invariants();

            let vfs = SimVfs::new(s ^ 0x4242);
            let engine = Engine::create(Arc::new(vfs.clone()), cfg.clone()).unwrap();
            let mut target = common::EngineTarget::new(&engine);
            let mut prev_wal = engine.wal_appended_bytes();
            let actual = execute_steps(&mut target, &ops, |t, op_idx| {
                let now_wal = t.engine.wal_appended_bytes();
                if is_lsm_family
                    && matches!(&ops[op_idx], Op::BulkLoadExtra { rows } if !rows.is_empty())
                    && now_wal == prev_wal
                {
                    direct_bulk_loads += 1;
                }
                prev_wal = now_wal;
                if (op_idx + 1).is_multiple_of(35) {
                    let _ = t.engine.checkpoint();
                    prev_wal = t.engine.wal_appended_bytes();
                }
            });
            for (i, (a, b)) in actual.iter().zip(&expected).enumerate() {
                assert_eq!(a, b, "{:?} seed {s} op {i}: {:?}", cfg.row_storage, ops[i]);
            }
            fts_total += target.fts_searches;
            jbm_total += target.json_bitmap_reads + target.json_bitmap_fallbacks;
            bulk_total += target.bulk_loads;

            // Every fourth seed deterministically verifies crash-and-reopen preserves durable
            // items, FTS, JSON bitmap, and any live auxiliary table.
            if seed_idx.is_multiple_of(4) {
                let live_items = engine.begin_read_only().scan(ITEMS).unwrap();
                let live_extra = engine
                    .begin_read_only()
                    .table(&rizzdb_core::ObjectName::in_public(
                        rizzdb_model::history::EXTRA,
                    ))
                    .ok()
                    .map(|et| engine.begin_read_only().scan(et).unwrap());
                let fts_live = ops
                    .iter()
                    .rev()
                    .find(|o| matches!(o, Op::CreateFts | Op::DropFts))
                    .is_some_and(|o| matches!(o, Op::CreateFts));
                let live_fts_hits = fts_live.then(|| {
                    engine
                        .fts_search(rizzdb_model::history::ITEMS_FTS, "quartz", 32)
                        .unwrap()
                        .matched
                });

                drop(target);
                drop(engine);
                let recovered = Engine::open(Arc::new(vfs.crash(s ^ 0x9999)), cfg.clone()).unwrap();
                assert_eq!(recovered.begin_read_only().scan(ITEMS).unwrap(), live_items);
                if let Some(expected_extra) = live_extra {
                    let et = recovered
                        .begin_read_only()
                        .table(&rizzdb_core::ObjectName::in_public(
                            rizzdb_model::history::EXTRA,
                        ))
                        .unwrap();
                    assert_eq!(
                        recovered.begin_read_only().scan(et).unwrap(),
                        expected_extra
                    );
                }
                if let Some(expected_hits) = live_fts_hits {
                    let got = recovered
                        .fts_search(rizzdb_model::history::ITEMS_FTS, "quartz", 32)
                        .unwrap()
                        .matched;
                    assert_eq!(got, expected_hits);
                }
                crashes_checked += 1;
            }
        });
    }
    if seed::env_seed().is_none() {
        assert!(fts_total >= 30, "expected FTS searches: {fts_total}");
        assert!(jbm_total >= 30, "expected JSON bitmap queries: {jbm_total}");
        assert!(bulk_total >= 15, "expected bulk loads: {bulk_total}");
        assert!(
            direct_bulk_loads >= 6,
            "expected direct-run WAL-bypass bulk loads: {direct_bulk_loads}"
        );
        assert_eq!(
            crashes_checked, 18,
            "expected 18 deterministic crash checks: {crashes_checked}"
        );
    }
}

/// Multi-seed black-box Snapshot Isolation concurrency sweep across `Reference`, `Lsm`, and
/// `Column` storage (`ADR-0002`, `ADR-0003`).
#[test]
fn snapshot_isolation_blackbox_concurrency_sweep() {
    for storage in [
        rizzdb_txn::RowStorage::Reference,
        rizzdb_txn::RowStorage::Lsm,
        rizzdb_txn::RowStorage::Column,
    ] {
        seed::for_each_seed(8, |s| {
            common::si_checker::run_si_concurrency_history_check(s, storage, 4, 24);
        });
    }
}
