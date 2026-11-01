//! Exit criteria 1, 4 and 5: the engine equals the model on generated histories (with GC), and
//! recovers after a crash to a model state between the last acknowledged and last written commit.

#![allow(clippy::unwrap_used)]

mod common;

use std::sync::Arc;

use nexdb_core::{Error, TableId, Timestamp};
use nexdb_log::{DurableConfig, SimVfs};
use nexdb_model::history::{HistoryConfig, OpResult, execute, generate};
use nexdb_model::{Model, seed};
use nexdb_txn::{Engine, EngineConfig};
use rand::{Rng, SeedableRng};
use rand_chacha::ChaCha8Rng;

const ITEMS: TableId = TableId::ZERO;

fn config() -> EngineConfig {
    EngineConfig {
        durable: DurableConfig {
            segment_size: 4096,
            phase_probe: None,
        },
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
    seed::for_each_seed(10_000, |s| {
        let ops = generate(s, &history_config());
        let expected = execute(&mut Model::new(), &ops);
        let engine = Engine::create(Arc::new(SimVfs::new(s)), config()).unwrap();
        let actual = execute(&mut common::EngineTarget { engine: &engine }, &ops);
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
        assert_eq!(
            engine.version_count(ITEMS),
            live,
            "GC without pins leaves one version per live row"
        );
    });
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
        let results = execute(&mut common::EngineTarget { engine: &engine }, &ops);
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
            assert!(
                results
                    .iter()
                    .all(|r| !matches!(r, OpResult::Committed(Some(ts)) if ts.get() > acked))
            );
        }
        drop(engine);
        let recovered = Engine::open(Arc::new(vfs.crash(rng.random())), config()).unwrap();
        let k = recovered.visible_ts().get();
        assert!(
            acked <= k && k <= written,
            "recovered {k}, acknowledged {acked}, written {written}"
        );
        let expected = model.scan_at(ITEMS, Timestamp::new(k)).unwrap();
        assert_eq!(recovered.begin().scan(ITEMS).unwrap(), expected);
    });
}
