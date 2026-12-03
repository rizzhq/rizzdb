//! Phase 30b item 7 (ADR-0042 decision 6, criterion 4, I4): `Engine::close` returns the seal's
//! error and an unresolved background failure; it finishes a compaction job in memory, so a
//! reopen's orphan scan removes nothing; a drop without `close` runs the same steps and
//! reports through the event sink.

#![allow(clippy::unwrap_used)]

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

use rizzdb_core::{ColumnDef, ColumnId, DataType, Error, Row, TableDefInput, TableId, Value};
use rizzdb_log::{SimVfs, Vfs};
use rizzdb_txn::{
    Engine, EngineConfig, Event, EventSink, LsmConfig, Maintenance, RowStorage, SimClock, TaskName,
    WalPreallocation,
};

/// Records every event.
#[derive(Default)]
struct Events(Mutex<Vec<Event>>);

impl EventSink for Events {
    fn event(&self, e: &Event) {
        self.0.lock().unwrap().push(e.clone());
    }
}

fn items() -> TableDefInput {
    let col = |name: &str| ColumnDef {
        name: name.to_owned(),
        data_type: DataType::Int64,
        nullable: false,
    };
    TableDefInput {
        name: "items".to_owned(),
        columns: vec![col("k"), col("cat")],
        primary_key: vec![ColumnId::ZERO],
    }
}

fn config(events: &Arc<Events>) -> EngineConfig {
    EngineConfig {
        row_storage: RowStorage::Lsm,
        maintenance: Maintenance::Manual,
        clock: SimClock::new(),
        events: events.clone(),
        lsm: LsmConfig {
            memory_budget: 1 << 20,
            l0_trigger: 2,
            ..LsmConfig::default()
        }
        .with_memtable_bytes(1 << 20),
        ..EngineConfig::default()
    }
}

/// Commits the rows `j * 2 + offset` for `j` in `0..n` (interleaved keys: runs overlap).
fn insert(e: &Engine, t: TableId, n: i64, offset: i64) {
    let mut tx = e.begin();
    for j in 0..n {
        let k = j * 2 + offset;
        tx.insert(t, Row::new(vec![Value::Int64(k), Value::Int64(k % 7)]))
            .unwrap();
    }
    tx.commit().unwrap();
}

/// The seal's error (the WAL's sync fails) is what `close` returns; a drop without `close`
/// sends it as `Event::Closed`, and a clean drop sends `Closed { error: None }`.
#[test]
fn close_returns_the_seal_error_and_a_drop_reports_it() {
    for explicit in [true, false] {
        let events = Arc::new(Events::default());
        let vfs = SimVfs::new(1);
        let e = Engine::create(Arc::new(vfs.clone()), config(&events)).unwrap();
        let (t, _) = e.create_table(items()).unwrap();
        insert(&e, t, 10, 0);
        vfs.fail_syncs_matching("wal-");
        if explicit {
            assert_eq!(e.close(), Err(Error::CommitOutcomeUnknown));
            assert!(
                events.0.lock().unwrap().is_empty(),
                "close reports to its caller"
            );
        } else {
            drop(e);
            assert_eq!(
                *events.0.lock().unwrap(),
                vec![Event::Closed {
                    error: Some(Error::CommitOutcomeUnknown)
                }]
            );
        }
    }
    let events = Arc::new(Events::default());
    drop(Engine::create(Arc::new(SimVfs::new(2)), config(&events)).unwrap());
    assert_eq!(
        *events.0.lock().unwrap(),
        vec![Event::Closed { error: None }]
    );
}

/// Criterion 2: an unresolved background failure (here a WAL spare that failed) is what
/// `close` returns when the seal succeeds.
#[test]
fn close_returns_an_unresolved_background_failure() {
    let events = Arc::new(Events::default());
    let vfs = SimVfs::new(3);
    let mut cfg = config(&events);
    cfg.wal_preallocation = WalPreallocation::On;
    let e = Engine::create(Arc::new(vfs.clone()), cfg).unwrap();
    let (t, _) = e.create_table(items()).unwrap();
    vfs.fail_syncs_matching("wal-spare");
    e.maintain_storage();
    vfs.clear_faults();
    insert(&e, t, 10, 0);
    let recorded = e.background_errors();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].task, TaskName::WalSpare);
    assert_eq!(e.close(), Err(recorded[0].error.clone()));
}

/// I4: a compaction job in memory at the close (picked and stepped once, its outputs partly
/// written) is finished by `close`: it installs, and a reopen's orphan scan finds none of its
/// outputs (only its retired inputs, which wait for an install's cleanup).
#[test]
fn close_finishes_a_compaction_in_progress_and_reopen_finds_no_orphaned_output() {
    let events = Arc::new(Events::default());
    let vfs = SimVfs::new(4);
    let cfg = || {
        let mut cfg = config(&events);
        cfg.lsm.level_base_bytes = 64 << 10;
        cfg.lsm.run_target_bytes = 16 << 10;
        cfg
    };
    let e = Engine::create(Arc::new(vfs.clone()), cfg()).unwrap();
    let (t, _) = e.create_table(items()).unwrap();
    e.checkpoint().unwrap(); // an entry: runs and compactions install durably
    for offset in 0..2 {
        insert(&e, t, 3_000, offset);
        assert!(e.lsm_freeze(t).unwrap());
        while e.lsm_flush(t).unwrap() {}
    }
    let runs = || -> BTreeSet<String> {
        vfs.list()
            .unwrap()
            .into_iter()
            .filter(|n| n.ends_with(".run"))
            .collect()
    };
    let inputs = runs();
    // Steps until a compaction that rewrites is in progress (trivial moves install at once;
    // level 1 above `level_base_bytes` is merged into level 2 in many steps).
    let mut n = 0;
    while !e.lsm_compact_step(t).unwrap() {
        n += 1;
        assert!(n < 20, "a multi-step compaction: {:?}", e.lsm_status(t));
    }
    assert!(runs().len() > inputs.len(), "outputs are being written");
    e.close().unwrap();
    let e = Engine::open(Arc::new(vfs.clone()), cfg()).unwrap();
    let report = e.recovery_report();
    // Every orphan the reopen finds is a retired input of the installed compaction (deleted at
    // the first install after the close, decision row 22), none of its outputs.
    let orphans: BTreeSet<String> = report
        .orphans_deleted
        .iter()
        .chain(&report.orphans_kept)
        .cloned()
        .collect();
    assert!(orphans.is_subset(&inputs), "no orphaned output: {report:?}");
    let referenced: BTreeSet<String> = e
        .current_manifest()
        .files()
        .map(|(kind, f)| rizzdb_log::files::file_name(f.id, kind))
        .filter(|n| n.ends_with(".run"))
        .collect();
    assert!(
        !referenced.is_subset(&inputs),
        "the compaction's outputs installed: {referenced:?}"
    );
    assert_eq!(e.begin().scan(t).unwrap().len(), 6_000);
    e.close().unwrap();
}
