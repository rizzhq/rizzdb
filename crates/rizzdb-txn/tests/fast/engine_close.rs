//! Engine close semantics (docs/internals/storage-and-wal.md I4): `Engine::close` returns the seal's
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
        name: rizzdb_core::ObjectName::in_public("items"),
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
            memory_budget: 4 << 20,
            l0_trigger: 2,
            ..LsmConfig::default()
        }
        .with_memtable_bytes(1 << 20),
        ..EngineConfig::default()
    }
}

/// Commits the rows `j * 2 + offset` for `j` in `0..n` (interleaved keys: runs overlap)
/// in non-spilling batches so the rows land in the active memtable for explicit `lsm_freeze`.
fn insert(e: &Engine, t: TableId, n: i64, offset: i64) {
    for start in (0..n).step_by(200) {
        let mut tx = e.begin();
        for j in start..(start + 200).min(n) {
            let k = j * 2 + offset;
            tx.insert(t, Row::new(vec![Value::Int64(k), Value::Int64(k % 7)]))
                .unwrap();
        }
        tx.commit().unwrap();
    }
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

/// Once `Engine::close` starts, concurrent auto-commit DDL and FTS/JSON-bitmap index creation
/// either finish before WAL seal or fail with `Error::Closed` — never appending to a sealed WAL
/// segment or racing `.fts`/`.jbm` sidecar persistence during shutdown.
#[test]
#[allow(clippy::disallowed_methods)]
fn post_close_ddl_and_sidecar_ops_return_closed_and_keep_wal_clean() {
    use std::sync::Barrier;

    let events = Arc::new(Events::default());
    let vfs = SimVfs::new(91);
    let e = Arc::new(Engine::create(Arc::new(vfs.clone()), config(&events)).unwrap());
    let (base_t, _) = e
        .create_table(TableDefInput {
            name: rizzdb_core::ObjectName::in_public("docs"),
            columns: vec![
                ColumnDef {
                    name: "id".to_owned(),
                    data_type: DataType::Int64,
                    nullable: false,
                },
                ColumnDef {
                    name: "body".to_owned(),
                    data_type: DataType::Text,
                    nullable: false,
                },
                ColumnDef {
                    name: "meta".to_owned(),
                    data_type: DataType::Json,
                    nullable: true,
                },
            ],
            primary_key: vec![ColumnId::ZERO],
        })
        .unwrap();
    {
        let mut tx = e.begin();
        tx.insert(
            base_t,
            Row::new(vec![
                Value::Int64(1),
                Value::Text("rust storage engine".into()),
                Value::Json(rizzdb_core::Json::parse(r#"{"kind":"db"}"#).unwrap()),
            ]),
        )
        .unwrap();
        tx.commit().unwrap();
    }

    let barrier = Arc::new(Barrier::new(4));
    let e1 = Arc::clone(&e);
    let b1 = Arc::clone(&barrier);
    let t_ddl = std::thread::spawn(move || {
        b1.wait();
        for i in 0..8 {
            let res = e1.create_table(TableDefInput {
                name: rizzdb_core::ObjectName::in_public(format!("race_tbl_{i}")),
                columns: vec![ColumnDef {
                    name: "id".to_owned(),
                    data_type: DataType::Int64,
                    nullable: false,
                }],
                primary_key: vec![ColumnId::ZERO],
            });
            if let Err(err) = res {
                assert_eq!(err, Error::Closed, "unexpected DDL error during close");
                break;
            }
        }
    });
    let e2 = Arc::clone(&e);
    let b2 = Arc::clone(&barrier);
    let t_fts = std::thread::spawn(move || {
        b2.wait();
        if let Err(err) = e2.create_fulltext_index("race_fts", base_t, vec![ColumnId::new(1)]) {
            assert_eq!(err, Error::Closed, "unexpected FTS error during close");
        }
    });
    let e3 = Arc::clone(&e);
    let b3 = Arc::clone(&barrier);
    let t_jbm = std::thread::spawn(move || {
        b3.wait();
        if let Err(err) = e3.create_json_bitmap_index("race_jbm", base_t, ColumnId::new(2)) {
            assert_eq!(err, Error::Closed, "unexpected JBM error during close");
        }
    });

    barrier.wait();
    // Shut down concurrently with the DDL workers, then verify every post-close DDL rejects with
    // `Error::Closed` and does not touch the sealed WAL.
    let close_res = e.close_shared();
    t_ddl.join().unwrap();
    t_fts.join().unwrap();
    t_jbm.join().unwrap();
    close_res.unwrap();

    assert_eq!(e.create_table(items()), Err(Error::Closed));
    assert_eq!(
        e.create_ordered_index("post_close_idx", base_t, vec![ColumnId::new(1)], false),
        Err(Error::Closed)
    );
    assert_eq!(
        e.create_fulltext_index("post_close_fts", base_t, vec![ColumnId::new(1)]),
        Err(Error::Closed)
    );
    assert_eq!(
        e.create_json_bitmap_index("post_close_jbm", base_t, ColumnId::new(2)),
        Err(Error::Closed)
    );
    assert_eq!(e.drop_table(base_t), Err(Error::Closed));
    drop(e);

    // Reopening from the same VFS must recover cleanly with zero WAL corruption or torn frames.
    let reopened = Engine::open(Arc::new(vfs), config(&events)).unwrap();
    assert_eq!(reopened.begin().scan(base_t).unwrap().len(), 1);
    reopened.close().unwrap();
}

/// A transient VFS write error while persisting a new `.fts` sidecar after WAL commit must keep
/// the committed fulltext index live and searchable in memory (and persist cleanly on close)
/// rather than detaching it with `remove_index`.
#[test]
fn fts_transient_disk_persist_error_keeps_committed_index_live_and_searchable() {
    let events = Arc::new(Events::default());
    let vfs = SimVfs::new(92);
    let e = Engine::create(Arc::new(vfs.clone()), config(&events)).unwrap();
    let (t, _) = e
        .create_table(TableDefInput {
            name: rizzdb_core::ObjectName::in_public("articles"),
            columns: vec![
                ColumnDef {
                    name: "id".to_owned(),
                    data_type: DataType::Int64,
                    nullable: false,
                },
                ColumnDef {
                    name: "title".to_owned(),
                    data_type: DataType::Text,
                    nullable: false,
                },
            ],
            primary_key: vec![ColumnId::ZERO],
        })
        .unwrap();
    {
        let mut tx = e.begin();
        tx.insert(
            t,
            Row::new(vec![
                Value::Int64(1),
                Value::Text("mvcc snapshot isolation".into()),
            ]),
        )
        .unwrap();
        tx.insert(
            t,
            Row::new(vec![
                Value::Int64(2),
                Value::Text("lsm compaction tuning".into()),
            ]),
        )
        .unwrap();
        tx.commit().unwrap();
    }

    // Fail `.fts` sidecar syncs during creation; WAL commit still succeeds and the FTS index must
    // stay live via the in-memory fallback instead of being detached.
    vfs.fail_syncs_matching("fts-");
    let (_, _) = e
        .create_fulltext_index("articles_fts", t, vec![ColumnId::new(1)])
        .unwrap();
    let hits = e.fts_search("articles_fts", "compaction", 10).unwrap();
    assert_eq!(hits.rows.len(), 1);
    assert_eq!(hits.rows[0].1.values()[0], Value::Int64(2));

    // Clear the transient fault, close cleanly (persisting the dirty FTS index), and verify after
    // reopen.
    vfs.clear_faults();
    e.close().unwrap();
    let reopened = Engine::open(Arc::new(vfs), config(&events)).unwrap();
    let hits = reopened
        .fts_search("articles_fts", "compaction", 10)
        .unwrap();
    assert_eq!(hits.rows.len(), 1);
    assert_eq!(hits.rows[0].1.values()[0], Value::Int64(2));
    reopened.close().unwrap();
}
