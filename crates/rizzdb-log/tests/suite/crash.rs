//! Crash-recovery harness.
//!
//! Records come from model histories. Each seed runs 2–3 cycles of "open or create,
//! commit and checkpoint until a random halt, crash", then checks that recovery lands on a
//! model state between the last acknowledged and the last written commit.

// Helpers outside #[test] functions are not covered by allow-unwrap-in-tests.
#![allow(clippy::unwrap_used)]

use std::collections::BTreeMap;
use std::sync::Arc;

use rand::{RngExt, SeedableRng};
use rand_chacha::ChaCha8Rng;
use rizzdb_core::{
    CatalogVersion, ColumnDef, ColumnId, DataType, Error, Row, RowId, TableDef, TableId, Timestamp,
    TxnId,
};
use rizzdb_log::testing::MirroredDurable;
use rizzdb_log::{
    CatalogChange, CatalogRecord, CommitRecord, DurableConfig, MutationOp, Phase, PhaseProbe,
    Record, RowMutation, SimVfs,
};
use rizzdb_model::history::{HistoryConfig, Op, OpResult, execute, generate, items_table};
use rizzdb_model::{Model, seed};

const SEEDS: usize = 5_000;
const ITEMS: TableId = TableId::ZERO;
const EXTRA: TableId = TableId::new(1);

/// A history turned into durable records, with the model as the oracle.
struct Workload {
    model: Model,
    /// `records[i]` has `commit_ts == i + 1`.
    records: Vec<Record>,
    /// Durable timestamp of the `extra` table's creation, if any.
    extra_at: Option<u64>,
}

impl Workload {
    fn new(seed: u64, rng: &mut ChaCha8Rng) -> Self {
        let ops = generate(seed, &HistoryConfig::default());
        let mut model = Model::new();
        let results = execute(&mut model, &ops);
        let commits: Vec<(u64, u32)> = ops
            .iter()
            .zip(&results)
            .filter_map(|(op, r)| match (op, r) {
                (Op::Commit { txn }, OpResult::Committed(Some(ts))) => Some((ts.get(), *txn)),
                _ => None,
            })
            .collect();
        let last_model_ts = model.visible_ts().get();
        let extra_at = rng
            .random_bool(0.5)
            .then(|| rng.random_range(2..=last_model_ts + 1));
        let mut w = Workload {
            model,
            records: Vec::new(),
            extra_at,
        };
        let items = items_table();
        let pk_id = rizzdb_core::IndexId::ZERO;
        let items_pk_cols = items.primary_key.clone();
        let items_table_def = TableDef {
            id: ITEMS,
            name: items.name,
            columns: items.columns,
            primary_key: items.primary_key,
            primary_key_index: Some(pk_id),
            storage: Default::default(),
            evolution: Default::default(),
            constraints: Default::default(),
        };
        let items_pk = rizzdb_core::IndexDef {
            id: pk_id,
            name: format!("{}_pkey", items_table_def.name),
            table: ITEMS,
            kind: rizzdb_core::IndexKind::Ordered {
                desc: vec![false; items_pk_cols.len()],
                columns: items_pk_cols,
                unique: true,
            },
        };
        w.records.push(Record::Catalog(CatalogRecord {
            commit_ts: Timestamp::new(1),
            catalog_version: CatalogVersion::new(1),
            change: CatalogChange::CreateTableWithIndexes {
                table: items_table_def,
                indexes: vec![items_pk],
            },
        }));
        for (m, txn) in commits {
            let d = w.durable_ts(m);
            if w.extra_at == Some(d - 1) {
                w.push_extra();
            }
            let mutations = w
                .model
                .writes_at(Timestamp::new(m))
                .into_iter()
                .map(|(table, row_id, row)| RowMutation {
                    table,
                    row_id,
                    op: row.map_or(MutationOp::Delete, MutationOp::Put),
                })
                .collect();
            let catalog_version = CatalogVersion::new(if w.extra_at.is_some_and(|j| d > j) {
                2
            } else {
                1
            });
            w.records.push(Record::Commit(CommitRecord {
                commit_ts: Timestamp::new(d),
                txn_id: TxnId::new(u64::from(txn) + 1),
                catalog_version,
                mutations,
            }));
        }
        if w.extra_at == Some(w.records.len() as u64 + 1) {
            w.push_extra();
        }
        assert!(w.extra_at.is_none_or(|j| j <= w.records.len() as u64));
        w
    }

    fn push_extra(&mut self) {
        let ts = self.records.len() as u64 + 1;
        assert_eq!(Some(ts), self.extra_at);
        let pk_id = rizzdb_core::IndexId::new(1);
        let extra_def = TableDef {
            id: EXTRA,
            name: "extra".to_owned(),
            columns: vec![ColumnDef {
                name: "id".to_owned(),
                data_type: DataType::Int64,
                nullable: false,
            }],
            primary_key: vec![ColumnId::ZERO],
            primary_key_index: Some(pk_id),
            storage: Default::default(),
            evolution: Default::default(),
            constraints: Default::default(),
        };
        let extra_pk = rizzdb_core::IndexDef {
            id: pk_id,
            name: "extra_pkey".to_owned(),
            table: EXTRA,
            kind: rizzdb_core::IndexKind::Ordered {
                columns: vec![ColumnId::ZERO],
                desc: vec![false],
                unique: true,
            },
        };
        self.records.push(Record::Catalog(CatalogRecord {
            commit_ts: Timestamp::new(ts),
            catalog_version: CatalogVersion::new(2),
            change: CatalogChange::CreateTableWithIndexes {
                table: extra_def,
                indexes: vec![extra_pk],
            },
        }));
    }

    /// Durable timestamp of model timestamp `m`.
    fn durable_ts(&self, m: u64) -> u64 {
        m + u64::from(self.extra_at.is_some_and(|j| m >= j))
    }

    /// Model timestamp whose state durable timestamp `d` must equal.
    fn model_ts(&self, d: u64) -> u64 {
        d - u64::from(self.extra_at.is_some_and(|j| d >= j))
    }

    /// Checks the recovered state at `k`.
    fn check(&self, db: &MirroredDurable) {
        let state = db.state();
        let k = state.visible_ts.get();
        let tables = u64::from(k >= 1) + u64::from(self.extra_at.is_some_and(|j| k >= j));
        assert_eq!(
            state.catalog_version,
            CatalogVersion::new(tables),
            "catalog at {k}"
        );
        assert_eq!(state.tables.len() as u64, tables);
        if k == 0 {
            return;
        }
        for (table, def) in state.tables.values().map(|t| (t.def.id, &t.def)) {
            let expected = self.records.iter().find_map(|r| match r {
                Record::Catalog(CatalogRecord {
                    change:
                        CatalogChange::CreateTable(d)
                        | CatalogChange::CreateTableWithIndexes { table: d, .. },
                    ..
                }) if d.id == table => Some(d),
                _ => None,
            });
            assert_eq!(Some(def), expected, "definition of table {table}");
        }
        let items = &state.tables[&ITEMS];
        assert_eq!(items.created_at, Timestamp::new(1));
        let expected: Vec<(RowId, (Timestamp, Row))> = self
            .model
            .versions_at(ITEMS, Timestamp::new(self.model_ts(k)))
            .unwrap()
            .into_iter()
            .map(|(id, m, row)| (id, (Timestamp::new(self.durable_ts(m.get())), row)))
            .collect();
        let actual: Vec<_> = items.rows.iter().map(|(id, v)| (*id, v.clone())).collect();
        assert_eq!(actual, expected, "items rows at {k}");
        if let Some(extra) = state.tables.get(&EXTRA) {
            assert_eq!(Some(extra.created_at.get()), self.extra_at);
            assert!(extra.rows.is_empty());
        }
        // High-water marks exceed every id in a durable record.
        for record in &self.records[..k as usize] {
            if let Record::Commit(c) = record {
                assert!(state.next_txn_id > c.txn_id, "next_txn_id at {k}");
                for m in &c.mutations {
                    assert!(
                        state.tables[&m.table].next_sequence > m.row_id.sequence,
                        "next_sequence at {k}"
                    );
                }
            }
        }
    }
}

fn config(segment_size: u64, probe: Option<PhaseProbe>) -> DurableConfig {
    DurableConfig {
        segment_size,
        phase_probe: probe,
        ..DurableConfig::default()
    }
}

/// Opens a crashed directory, or re-creates it if bootstrap never completed.
fn reopen(vfs: &SimVfs, segment_size: u64, created: bool) -> MirroredDurable {
    match MirroredDurable::open(Arc::new(vfs.clone()), config(segment_size, None)) {
        Ok(db) => db,
        Err(Error::NotADatabase) if !created => {
            MirroredDurable::create(Arc::new(vfs.clone()), config(segment_size, None)).unwrap()
        }
        Err(e) => panic!("recovery failed: {e:?}"),
    }
}

fn run_seed(seed: u64, coverage: &mut BTreeMap<Phase, u64>) {
    let mut rng = ChaCha8Rng::seed_from_u64(seed);
    let w = Workload::new(seed, &mut rng);
    let segment_size = if rng.random_bool(0.5) { 1024 } else { 4096 };
    let mut vfs = SimVfs::new(rng.random());
    let mut created = false;
    // Every acknowledged commit must survive; nothing beyond the last written one may appear.
    let (mut acked, mut written) = (0usize, 0usize);
    let mut next = 0usize; // index of the next record to commit
    let verify = |db: &MirroredDurable, acked: usize, written: usize| -> usize {
        let k = db.state().visible_ts.get() as usize;
        assert!(
            acked <= k && k <= written,
            "recovered {k}, acknowledged {acked}, written {written}"
        );
        w.check(db);
        k
    };
    // Idempotent recovery: opening a recovered directory again changes nothing.
    let check_idempotent = |vfs: &SimVfs, db: &MirroredDurable| {
        let files = vfs_files(vfs);
        let again =
            MirroredDurable::open(Arc::new(vfs.clone()), config(segment_size, None)).unwrap();
        assert_eq!(again.state(), db.state(), "second open changed the state");
        assert_eq!(vfs_files(vfs), files, "second open changed files");
    };
    for _cycle in 0..rng.random_range(2..=3) {
        let probe = PhaseProbe::default();
        let budget = 60 + 40 * (w.records.len() - next) as u64;
        vfs.halt_after(rng.random_range(0..budget));
        let mut halted_in: Option<Phase> = None;
        let mut note_halt = |vfs: &SimVfs| {
            if vfs.halted() && halted_in.is_none() {
                halted_in = Some(probe.get());
            }
        };
        // Open directly on the crashed directory, so halts also hit recovery steps 4 and 5.
        let opened = if created {
            MirroredDurable::open(
                Arc::new(vfs.clone()),
                config(segment_size, Some(probe.clone())),
            )
        } else {
            MirroredDurable::create(
                Arc::new(vfs.clone()),
                config(segment_size, Some(probe.clone())),
            )
        };
        note_halt(&vfs);
        if let Err(e) = &opened {
            assert_halt(&vfs, e);
        }
        if let Ok(mut db) = opened {
            // A completed open or create re-persisted everything it recovered.
            let k = if created {
                verify(&db, acked, written)
            } else {
                0
            };
            created = true;
            (acked, written, next) = (k, k, k);
            let mut until_checkpoint = rng.random_range(1..=10);
            while next < w.records.len() {
                written = written.max(next + 1);
                let committed = db.commit(w.records[next].clone());
                note_halt(&vfs);
                if let Err(e) = committed {
                    assert!(
                        vfs.halted() && e == Error::CommitOutcomeUnknown,
                        "commit failed without a halt: {e:?}"
                    );
                    break;
                }
                next += 1;
                acked = next;
                until_checkpoint -= 1;
                if until_checkpoint == 0 {
                    until_checkpoint = rng.random_range(1..=10);
                    let checkpointed = db.checkpoint();
                    note_halt(&vfs);
                    if let Err(e) = checkpointed {
                        assert_halt(&vfs, &e);
                        break;
                    }
                }
            }
        }
        match halted_in {
            Some(phase) => *coverage.entry(phase).or_default() += 1,
            None => assert_eq!(
                next,
                w.records.len(),
                "a cycle without a halt commits everything"
            ),
        }
        vfs = vfs.crash(rng.random());
        if created {
            // Everything is durable after a crash, so crashing again yields an identical
            // directory: recover that copy cleanly and check bounds and idempotency on it.
            let copy = vfs.crash(rng.random());
            let db = reopen(&copy, segment_size, created);
            verify(&db, acked, written);
            check_idempotent(&copy, &db);
        }
        if !created {
            // Bootstrap never completed: the directory is not a database or an empty one.
            match MirroredDurable::open(Arc::new(vfs.clone()), config(segment_size, None)) {
                Err(Error::NotADatabase) => {}
                Ok(db) => {
                    assert_eq!(db.state().visible_ts, Timestamp::ZERO);
                    created = true;
                }
                Err(e) => panic!("after interrupted create: {e:?}"),
            }
        }
    }
    let db = reopen(&vfs, segment_size, created);
    verify(&db, acked, written);
    check_idempotent(&vfs, &db);
}

/// A failure during a halted run must be the halt (an I/O error), nothing else.
fn assert_halt(vfs: &SimVfs, e: &Error) {
    assert!(
        vfs.halted() && matches!(e, Error::Io { .. }),
        "failed without a halt: {e:?}"
    );
}

/// File names and contents. Recovery recreates the empty segment after the recovered state
/// with a fresh salt, so a header-only segment is compared without its salt and CRC.
fn vfs_files(vfs: &SimVfs) -> Vec<(String, Vec<u8>)> {
    use rizzdb_log::Vfs;
    use rizzdb_log::wal::{HEADER_LEN, parse_segment_name};
    vfs.list()
        .unwrap()
        .into_iter()
        .map(|n| {
            let mut data = vfs.open(&n).unwrap().read_all().unwrap();
            if parse_segment_name(&n).is_some() && data.len() == HEADER_LEN {
                data[16..].fill(0);
            }
            (n, data)
        })
        .collect()
}

#[test]
fn slow_crash_recovery_matches_model() {
    let mut coverage = BTreeMap::new();
    seed::for_each_seed(SEEDS, |s| run_seed(s, &mut coverage));
    eprintln!("halt coverage: {coverage:#?}");
    if seed::env_seed().is_some() {
        return;
    }
    // About 25 % of the counts observed on 2026-11-01 (see the spec's Implementation notes).
    let minimums = [
        (Phase::Create, 24),
        (Phase::Append, 67),
        (Phase::Rollover, 4),
        (Phase::CheckpointWrite, 26),
        (Phase::ManifestWrite, 18),
        (Phase::CheckpointCleanup, 33),
        (Phase::RecoveryRepersist, 350),
        (Phase::RecoveryCleanup, 135),
    ];

    for (phase, minimum) in minimums {
        let actual = coverage.get(&phase).copied().unwrap_or(0);
        assert!(
            actual >= minimum,
            "coverage: {phase:?} = {actual}, expected at least {minimum}"
        );
    }
}

/// Exit criterion 2: one injected write or sync failure, a restart without a crash, more
/// commits, then a crash.
fn run_fault_seed(seed: u64) {
    let mut rng = ChaCha8Rng::seed_from_u64(seed);
    let w = Workload::new(seed, &mut rng);
    let vfs = SimVfs::new(rng.random());
    let mut db = MirroredDurable::create(Arc::new(vfs.clone()), config(1024, None)).unwrap();
    let fault_at = rng.random_range(0..w.records.len());
    let fault_in_checkpoint = rng.random_bool(0.3);
    let mut next = 0;
    while next < fault_at {
        db.commit(w.records[next].clone()).unwrap();
        next += 1;
    }
    match rng.random_range(0..3) {
        0 => vfs.fail_writes(1.0),
        1 => vfs.fail_syncs(1.0),
        _ => vfs.fail_syncs_matching("MANIFEST-"),
    }
    let (acked, written) = if fault_in_checkpoint {
        let result = db.checkpoint();
        vfs.clear_faults();
        if fault_at == 0 {
            assert_eq!(result, Ok(()), "nothing to checkpoint: no-op");
        } else {
            assert!(matches!(result, Err(Error::Io { .. })), "{result:?}");
        }
        // The database stays usable after a failed checkpoint.
        if next < w.records.len() {
            db.commit(w.records[next].clone()).unwrap();
            next += 1;
        }
        (next, next)
    } else {
        let result = db.commit(w.records[next].clone());
        vfs.clear_faults();
        if result.is_ok() {
            // Only the manifest-sync fault was armed; commits do not sync manifests.
            next += 1;
            (next, next)
        } else {
            assert_eq!(result, Err(Error::CommitOutcomeUnknown));
            assert_eq!(db.commit(w.records[next].clone()), Err(Error::Poisoned));
            assert_eq!(db.checkpoint(), Err(Error::Poisoned));
            (next, next + 1)
        }
    };
    drop(db);
    // Either restart without an OS crash (readable but lost bytes may be replayed and
    // re-persisted), or crash straight away.
    let vfs = if rng.random_bool(0.5) {
        vfs
    } else {
        vfs.crash(rng.random())
    };
    let mut db = MirroredDurable::open(Arc::new(vfs.clone()), config(1024, None)).unwrap();
    let k = db.state().visible_ts.get() as usize;
    assert!(
        acked <= k && k <= written,
        "restart at {k}, acknowledged {acked}, written {written}"
    );
    w.check(&db);
    let mut next = k;
    for _ in 0..rng.random_range(1..=5) {
        if next == w.records.len() {
            break;
        }
        db.commit(w.records[next].clone()).unwrap();
        next += 1;
    }
    drop(db);
    for crash_seed in 0..3 {
        let after = vfs.crash(rng.random::<u64>() ^ crash_seed);
        let db = MirroredDurable::open(Arc::new(after), config(1024, None)).unwrap();
        assert_eq!(
            db.state().visible_ts.get() as usize,
            next,
            "commits acknowledged after the restart survive"
        );
        w.check(&db);
    }
}

#[test]
fn slow_injected_failures_then_restart_and_crash() {
    seed::for_each_seed(1_000, run_fault_seed);
}
