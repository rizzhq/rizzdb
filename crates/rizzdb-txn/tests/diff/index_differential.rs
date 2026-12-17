//! Index lookups and facet counts equal the model across
//! maintenance, rebuilds, disconnects, GC and crashes.

#![allow(clippy::unwrap_used)]

use crate::common;

use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;
use std::time::Duration;

use rand::{RngExt, SeedableRng};
use rand_chacha::ChaCha8Rng;
use rizzdb_core::{ColumnId, TableId, Value};
use rizzdb_log::{DurableConfig, SimVfs};
use rizzdb_model::history::{CATEGORIES, HistoryConfig, execute, generate, items_table};
use rizzdb_model::{Model, seed};
use rizzdb_txn::{Engine, EngineConfig};

fn config(capacity: usize) -> EngineConfig {
    let mut cfg = EngineConfig {
        durable: DurableConfig {
            segment_size: 4096,
            phase_probe: None,
            ..DurableConfig::default()
        },
        stream_capacity: capacity,
        maintenance: rizzdb_txn::Maintenance::Manual,
        ..EngineConfig::default()
    };
    cfg.test.skip_dml_row_locks = true;
    cfg
}

#[derive(Debug, Default)]
struct Totals {
    index: usize,
    fallback: usize,
    resets: usize,
    disconnects: usize,
    rebuilds: usize,
    candidates: usize,
    false_positives: usize,
    bits_pruned: usize,
    kept_for_older: usize,
    rounds_kept_for_older: usize,
    prunes_skipped: usize,
}

fn run(histories: usize, cfg: &HistoryConfig, capacity: usize) -> Totals {
    let mut t = Totals::default();
    seed::for_each_seed(histories, |s| {
        let ops = generate(s, cfg);
        let expected = execute(&mut Model::new(), &ops);
        let engine = Engine::create(Arc::new(SimVfs::new(s)), config(capacity)).unwrap();
        let mut target = common::EngineTarget::new(&engine);
        let actual = execute(&mut target, &ops);
        for (i, (a, b)) in actual.iter().zip(&expected).enumerate() {
            assert_eq!(a, b, "op {i}: {:?}", ops[i]);
        }
        t.index += target.index_scans;
        t.fallback += target.index_fallbacks;
        let st = engine.index_stats();
        t.resets += st.resets.load(Relaxed);
        t.disconnects += st.disconnects.load(Relaxed);
        t.rebuilds += st.rebuilds.load(Relaxed);
        t.candidates += st.candidates.load(Relaxed);
        t.false_positives += st.false_positives.load(Relaxed);
        t.bits_pruned += st.bits_pruned.load(Relaxed);
        t.kept_for_older += st.bits_kept_for_older.load(Relaxed);
        t.rounds_kept_for_older += st.prune_rounds_kept_for_older.load(Relaxed);
        t.prunes_skipped += st.prunes_skipped.load(Relaxed);
    });
    eprintln!("{t:?}");
    t
}

fn assert_minimums(checks: &[(&str, usize, usize)]) {
    for (name, actual, minimum) in checks {
        assert!(
            actual >= minimum,
            "coverage: {name} = {actual}, expected at least {minimum}"
        );
    }
}

/// Differential A: small stream capacity, so disconnects and rebuilds are common.
#[test]
fn index_queries_match_model_on_10k_histories() {
    let cfg = HistoryConfig {
        gc_ratio: 0.05,
        index_ratio: 0.3,
        ..HistoryConfig::default()
    };
    let t = run(10_000, &cfg, 3);
    if seed::env_seed().is_some() {
        return;
    }
    // About 25 % of the counts observed on 2026-11-01 (spec Implementation notes).
    assert!(
        t.index * 100 >= (t.index + t.fallback) * 85,
        "index-path share {}/{}",
        t.index,
        t.index + t.fallback
    );
    // An attached index is applied in the commit section, so a full stream does not
    // disconnect it; resets of an attached index come from rebuild requests (observed ~27 537).
    assert_eq!(t.disconnects, 0, "no apply fails in these histories");
    assert_minimums(&[
        ("resets of an attached index", t.resets, 6_800),
        ("rebuild requests", t.rebuilds, 7_400),
        ("candidates", t.candidates, 56_000),
        ("false positives", t.false_positives, 7_300),
        ("pruned bits", t.bits_pruned, 17_000),
    ]);
}

/// Differential B: large capacity and frequent GC, so bitmaps live long, go stale and are pruned.
#[test]
fn index_queries_match_model_with_long_lived_bitmaps() {
    let cfg = HistoryConfig {
        gc_ratio: 0.2,
        index_ratio: 0.3,
        ..HistoryConfig::default()
    };
    let t = run(2_000, &cfg, 65_536);
    if seed::env_seed().is_some() {
        return;
    }
    assert!(
        t.index * 100 >= (t.index + t.fallback) * 85,
        "index-path share {}/{}",
        t.index,
        t.index + t.fallback
    );
    assert_minimums(&[
        ("false positives", t.false_positives, 1_000),
        ("pruned bits", t.bits_pruned, 4_500),
    ]);
    // The index never lags the authority, so a batch row (last touched at or below
    // the horizon) has no newer version unless a commit lands between its batch selection
    // and its keep-set capture; these histories never interleave so ("kept for an older
    // version" is covered by `index::tests::per_row_prune_matches_p0_dirty_set` through the
    // prune hook, and by `tests/index.rs`).
    assert_eq!((t.kept_for_older, t.rounds_kept_for_older), (0, 0));
}

/// Index lookups and facets at `k` equal the model's state at `k`.
fn assert_index_answers(engine: &Engine, model: &Model, k: rizzdb_core::Timestamp) {
    let i = common::ITEMS_INDEX;
    assert!(engine.wait_for_index(i, k, Duration::from_secs(1)));
    let rows = model.scan_at(TableId::ZERO, k).unwrap();
    let tx = engine.begin();
    for cat in CATEGORIES {
        let v = Value::text(cat);
        let expected: Vec<_> = rows
            .iter()
            .filter(|(_, row)| row.values()[1] == v)
            .cloned()
            .collect();
        assert_eq!(tx.index_lookup(i, &v).unwrap(), expected, "{cat} at {k}");
        let all = [
            ColumnId::ZERO,
            ColumnId::new(1),
            ColumnId::new(2),
            ColumnId::new(3),
        ];
        let projected: Vec<_> = expected
            .iter()
            .map(|(id, r)| (*id, r.values().to_vec()))
            .collect();
        assert_eq!(
            tx.index_scan(i, &v, &all).unwrap().rows(),
            projected,
            "{cat} at {k}"
        );
    }
    let mut facets: std::collections::BTreeMap<Value, usize> = Default::default();
    for (_, row) in &rows {
        *facets.entry(row.values()[1].clone()).or_default() += 1;
    }
    assert_eq!(
        tx.facet_counts(i).unwrap(),
        facets.into_iter().collect::<Vec<_>>()
    );
}

/// Exit criterion 3: index DDL is durable; after a crash in a history the index is rebuilt and
/// answers the model's state at the recovered timestamp.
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
        let mut run_cfg = config(3);
        run_cfg.clock = rizzdb_txn::testing::SimHaltClock::new(vfs.clone());
        let engine = Engine::create(Arc::new(vfs.clone()), run_cfg).unwrap();
        vfs.halt_after(rng.random_range(20..200));
        execute(&mut common::EngineTarget::new(&engine), &ops);
        drop(engine);
        let recovered = Engine::open(Arc::new(vfs.crash(rng.random())), config(3)).unwrap();
        if recovered.begin().index("items_category").is_none() {
            return; // the halt came before the index DDL was durable
        }
        assert_index_answers(&recovered, &model, recovered.visible_ts());
        checked += 1;
    });
    if seed::env_seed().is_none() {
        assert!(
            checked >= 200,
            "most crashes leave a durable index to rebuild: {checked}"
        );
    }
}

/// Exit criterion 3: halts around the `CreateIndex` append and around a checkpoint holding
/// indexes; whatever recovery finds, an index query answers correctly.
#[test]
fn crashes_around_index_ddl_and_checkpoints() {
    let (mut with_index, mut without, mut unknown, mut from_checkpoint) = (0, 0, 0, 0);
    for s in 0..200u64 {
        let mut rng = ChaCha8Rng::seed_from_u64(s);
        let vfs = SimVfs::new(rng.random());
        let mut run_cfg = config(65_536);
        run_cfg.clock = rizzdb_txn::testing::SimHaltClock::new(vfs.clone());
        let engine = Engine::create(Arc::new(vfs.clone()), run_cfg).unwrap();
        let mut model = Model::new();
        engine.create_table(items_table()).unwrap();
        model.create_table(items_table()).unwrap();
        let checkpoint_first = rng.random_bool(0.5);
        for k in 0..4 {
            let row = rizzdb_model::history::RowSpec {
                category: Arc::from(CATEGORIES[k % 3]),
                value: None,
                payload: None,
            }
            .to_row(k as i64);
            let mut tx = engine.begin();
            tx.insert(TableId::ZERO, row.clone()).unwrap();
            tx.commit().unwrap();
            let mut mtx = model.begin();
            mtx.insert(&mut model, TableId::ZERO, row).unwrap();
            model.commit(mtx).unwrap();
        }
        vfs.halt_after(rng.random_range(0..60));
        if checkpoint_first {
            let _ = engine.checkpoint();
        }
        match engine.create_index("items_category", TableId::ZERO, ColumnId::new(1)) {
            Ok(_) => {}
            Err(rizzdb_core::Error::CommitOutcomeUnknown) => unknown += 1,
            Err(e) => panic!("{e:?}"),
        }
        let checkpointed =
            engine.checkpoint().is_ok() && engine.begin().index("items_category").is_some();
        drop(engine);
        let recovered = Engine::open(Arc::new(vfs.crash(rng.random())), config(65_536)).unwrap();
        if recovered.begin().index("items_category").is_none() {
            without += 1;
            continue;
        }
        assert_index_answers(&recovered, &model, recovered.visible_ts());
        with_index += 1;
        from_checkpoint += usize::from(checkpointed);
    }
    eprintln!(
        "with index {with_index}, without {without}, outcome unknown {unknown}, from a checkpoint holding the index {from_checkpoint}"
    );
    assert!(with_index >= 20 && without >= 20 && unknown >= 20 && from_checkpoint >= 20);
}
