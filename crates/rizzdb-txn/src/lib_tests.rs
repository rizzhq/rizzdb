//! `lib.rs` tests (moved out of `lib.rs` in Phase 19): read-only transactions and the commit
//! section, authority opening, the install assertion, dirty tracking, lock ranks, GC and
//! maintenance waits.

use super::*;
use rizzdb_core::{ColumnDef, ColumnId, DataType, Error, Row, TableDef, TableDefInput, Value};
use rizzdb_log::manifest::{FullStateEntry, TableComponent};

use crate::checkpoint_capture::check_full_state_file;
use rizzdb_base::locks::in_commit_section;
#[cfg(debug_assertions)]
use rizzdb_base::locks::{rank, ranked};

fn engine_with_table(config: EngineConfig) -> Engine {
    let e = Engine::create(std::sync::Arc::new(rizzdb_log::SimVfs::new(1)), config).unwrap();
    e.create_table(TableDefInput {
        name: "t".to_owned(),
        columns: vec![ColumnDef {
            name: "k".to_owned(),
            data_type: DataType::Int64,
            nullable: false,
        }],
        primary_key: vec![ColumnId::ZERO],
    })
    .unwrap();
    e
}

/// Exit criterion 1: writes in a read-only transaction fail before any other check and
/// buffer nothing; its commit never takes the commit mutex, so it still answers after the
/// mutex was poisoned.
#[test]
fn read_only_transactions_reject_writes_and_skip_the_commit_mutex() {
    let e = engine_with_table(EngineConfig {
        maintenance: crate::Maintenance::Manual,
        ..EngineConfig::default()
    });
    let mut tx = e.begin();
    let id = tx
        .insert(TableId::ZERO, Row::new(vec![Value::Int64(1)]))
        .unwrap();
    tx.commit().unwrap();
    let mut ro = e.begin_read_only();
    assert_eq!(ro.kind(), TxnKind::ReadOnly);
    let row = Row::new(vec![Value::Int64(2)]);
    assert_eq!(
        ro.insert(TableId::ZERO, row.clone()),
        Err(Error::ReadOnlyTransaction)
    );
    // Before any other check: an unknown table and a missing row still report this.
    assert_eq!(
        ro.insert(TableId::new(9), row.clone()),
        Err(Error::ReadOnlyTransaction)
    );
    assert_eq!(
        ro.update(TableId::ZERO, id, row.clone()),
        Err(Error::ReadOnlyTransaction)
    );
    assert_eq!(
        ro.delete(TableId::ZERO, id),
        Err(Error::ReadOnlyTransaction)
    );
    assert!(!ro.has_writes(), "nothing buffered");
    let mut at = e.read_at(e.visible_ts()).unwrap();
    assert_eq!(at.kind(), TxnKind::ReadOnly);
    assert_eq!(
        at.delete(TableId::ZERO, id),
        Err(Error::ReadOnlyTransaction)
    );
    assert_eq!(e.begin().kind(), TxnKind::ReadWrite);
    // Poison the commit mutex.
    std::thread::scope(|scope| {
        let handle = scope.spawn(|| {
            let _section = e.commit.section.lock().unwrap();
            panic!("poison the commit mutex");
        });
        assert!(handle.join().is_err());
    });
    assert!(e.commit.section.is_poisoned());
    assert_eq!(ro.scan(TableId::ZERO).unwrap().len(), 1);
    assert_eq!(ro.commit(), Ok(None), "no commit mutex taken");
    assert_eq!(e.begin_read_only().commit(), Ok(None));
    let mut rw = e.begin();
    rw.insert(TableId::ZERO, row).unwrap();
    assert_eq!(rw.commit(), Err(Error::Poisoned));
}

/// The commit section never reads an authority (Phase 10 spec, exit criterion 5): a read
/// inside it panics in debug builds.
#[test]
#[cfg(debug_assertions)]
#[should_panic(expected = "the commit section read an authority")]
fn an_authority_read_in_the_commit_section_panics() {
    let e = engine_with_table(EngineConfig {
        maintenance: crate::Maintenance::Manual,
        ..EngineConfig::default()
    });
    let authority = e.table(TableId::ZERO).unwrap().reader.clone();
    let _section = e.commit_section().unwrap();
    let _ = authority.key_owner(
        e.visible_ts(),
        &rizzdb_core::Key::encode_typed(&[rizzdb_core::DataType::Int64], &[Value::Int64(1)])
            .unwrap(),
    );
}

/// The flag is per thread and ends with the guard: reads after the section, and the debug
/// cross-check inside it, are allowed.
#[test]
fn the_commit_section_flag_ends_with_its_guard() {
    let e = engine_with_table(EngineConfig {
        maintenance: crate::Maintenance::Manual,
        ..EngineConfig::default()
    });
    let authority = e.table(TableId::ZERO).unwrap().reader.clone();
    {
        let _section = e.commit_section().unwrap();
        let _check = rizzdb_base::locks::enter_cross_check();
        assert!(!in_commit_section());
        assert_eq!(
            authority
                .get(e.visible_ts(), rizzdb_core::RowId::new(0))
                .unwrap(),
            None
        );
    }
    assert!(!in_commit_section());
    assert_eq!(
        authority
            .key_owner(
                e.visible_ts(),
                &rizzdb_core::Key::encode_typed(
                    &[rizzdb_core::DataType::Int64],
                    &[Value::Int64(1)]
                )
                .unwrap()
            )
            .unwrap(),
        None
    );
}

/// `wait_until_covered`'s timeout runs on the engine clock (review finding 9): with a
/// background executor that never steps, it returns `false` once the `SimClock` passes the
/// deadline.
#[test]
fn wait_until_covered_times_out_on_sim_clock() {
    #[derive(Default)]
    struct Never;
    impl Executor for Never {
        fn spawn(&self, _name: TaskName, _task: Box<dyn FnMut() -> Step + Send>) -> TaskHandle {
            TaskHandle::new(|| ())
        }
        fn shutdown(&self) {}
    }
    let clock = SimClock::new();
    let e = engine_with_table(EngineConfig {
        maintenance: crate::Maintenance::Executor(std::sync::Arc::new(Never)),
        clock: clock.clone(),
        ..EngineConfig::default()
    });
    let (p, _) = e.create_index("i", TableId::ZERO, ColumnId::ZERO).unwrap();
    let done = std::sync::atomic::AtomicBool::new(false);
    std::thread::scope(|scope| {
        let waiter = scope.spawn(|| {
            let covered = e.wait_for_index(p, e.visible_ts(), std::time::Duration::from_secs(3600));
            done.store(true, Ordering::Release);
            covered
        });
        std::thread::sleep(std::time::Duration::from_millis(20));
        assert!(
            !done.load(Ordering::Acquire),
            "real time does not time it out"
        );
        // The waiter takes its deadline from the clock when it starts, before or (on a loaded
        // host) after the first advance: one more advance past the timeout ends the wait in
        // either case, so at most two are needed (review of item 7, F5).
        let finishes = || {
            // Up to 5 s of real time for the waiter to see the clock and return.
            for _ in 0..5_000 {
                if waiter.is_finished() {
                    return true;
                }
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            waiter.is_finished()
        };
        let past_timeout = std::time::Duration::from_secs(3601);
        clock.advance(past_timeout);
        if !finishes() {
            clock.advance(past_timeout);
            finishes();
        }
        if !waiter.is_finished() {
            // Release the waiter so that the scope can join it, then fail (not hang).
            clock.advance(std::time::Duration::from_secs(u64::from(u32::MAX)));
            let _ = waiter.join();
            panic!("the wait did not end after two advances past its timeout");
        }
        assert!(!waiter.join().unwrap(), "timed out");
    });
}

fn kv_def() -> TableDef {
    let col = |name: &str| ColumnDef {
        name: name.to_owned(),
        data_type: DataType::Int64,
        nullable: false,
    };
    TableDef {
        id: TableId::ZERO,
        name: "t".to_owned(),
        columns: vec![col("k"), col("v")],
        primary_key: vec![ColumnId::ZERO],
        storage: Default::default(),
        evolution: Default::default(),
    }
}

/// Phase 15 (code review of item 2a): a component of the other storage family than the
/// catalog's (an LSM entry for a reference table, a full-state entry for a column table) is
/// `CheckpointCorrupted`; a column table opens its LSM entry.
#[test]
fn open_authority_rejects_a_component_of_another_storage() {
    use rizzdb_log::manifest::{LsmEntry, LsmTree};
    let vfs = rizzdb_log::SimVfs::new(1);
    let locks = std::sync::Arc::new(locks::LockStats::new(false));
    let ts = Timestamp::new;
    let config = EngineConfig {
        row_storage: RowStorage::Lsm,
        maintenance: crate::Maintenance::Manual,
        ..EngineConfig::default()
    };
    let env = lsm::LsmEnv::new(
        std::sync::Arc::new(vfs.clone()),
        rizzdb_log::checkpoint::RetireQueue::default(),
        &config.lsm,
    );
    let open = |def: &TableDef, component: &TableComponent| {
        EngineInner::open_authority(&config, &locks, &env, def, ts(1), component, &vfs, &[])
    };
    let lsm_entry = TableComponent::Lsm(LsmEntry {
        indexes: Vec::new(),
        table: kv_def().id,
        replay_from: ts(3),
        next_sequence: 0,
        live_bytes: 0,
        rows: LsmTree::default(),
        keys: LsmTree::default(),
    });
    let full = TableComponent::FullState(rizzdb_log::manifest::FullStateEntry {
        table: kv_def().id,
        replay_from: ts(3),
        next_sequence: 0,
        file: None,
    });
    let reference = TableDef {
        storage: rizzdb_core::TableStorage::Reference,
        ..kv_def()
    };
    let column = TableDef {
        storage: rizzdb_core::TableStorage::Column,
        ..kv_def()
    };
    for (def, component) in [(&reference, &lsm_entry), (&column, &full)] {
        assert!(
            matches!(open(def, component), Err(Error::CheckpointCorrupted { .. })),
            "{:?} with {component:?}",
            def.storage
        );
    }
    assert!(
        open(&column, &lsm_entry).is_ok(),
        "a column table opens its LSM entry"
    );
}

/// Phase 13a item 5b: `open_authority` refuses an LSM component (13b) with `Unsupported`
/// naming the table, and a full-state file whose rows repeat a primary key (the reader
/// leaves uniqueness to the loading authority) with `CheckpointCorrupted`, for both
/// authority kinds; a valid file loads with coverage `[replay_from, replay_from]`, the
/// entry as its component and the entry's `next_sequence`.
#[test]
fn open_authority_checks_the_component() {
    use rizzdb_core::{RowChunk, RowId};
    use rizzdb_log::components::{TableFileHeader, TableFileWriter};
    use rizzdb_log::files::FileId;
    use rizzdb_log::manifest::{LsmEntry, LsmTree};
    let vfs = rizzdb_log::SimVfs::new(1);
    let locks = std::sync::Arc::new(locks::LockStats::new(false));
    let def = kv_def();
    let ts = Timestamp::new;
    let lsm = TableComponent::Lsm(LsmEntry {
        indexes: Vec::new(),
        table: def.id,
        replay_from: ts(3),
        next_sequence: 0,
        live_bytes: 0,
        rows: LsmTree::default(),
        keys: LsmTree::default(),
    });
    let config = EngineConfig {
        row_storage: RowStorage::Reference,
        maintenance: crate::Maintenance::Manual,
        ..EngineConfig::default()
    };
    let open = |c: &EngineConfig, component: &TableComponent| {
        let names = vfs.list().unwrap();
        let env = lsm::LsmEnv::new(
            std::sync::Arc::new(vfs.clone()),
            rizzdb_log::checkpoint::RetireQueue::default(),
            &c.lsm,
        );
        EngineInner::open_authority(c, &locks, &env, &def, ts(1), component, &vfs, &names)
    };
    assert!(matches!(
        open(&config, &lsm),
        Err(Error::Unsupported { message }) if message.contains("table t is stored as an LSM tree")
    ));
    let row = |k: i64| Row::new(vec![Value::Int64(k), Value::Int64(0)]);
    let rid = |s: u64| RowId::new(s);
    let write = |id: u64, keys: &[i64]| {
        let header = TableFileHeader {
            table: def.id,
            created_at: ts(1),
            written_at: ts(3),
            next_sequence: 10,
        };
        let mut w = TableFileWriter::new(&vfs, FileId(id), header).unwrap();
        let rows = keys
            .iter()
            .enumerate()
            .map(|(i, k)| (rid(i as u64), ts(2), row(*k)))
            .collect();
        w.push_chunk(&RowChunk {
            rows,
            resume_after: None,
        })
        .unwrap();
        let file = w.finish().unwrap();
        vfs.sync_dir().unwrap();
        TableComponent::FullState(FullStateEntry {
            table: def.id,
            replay_from: ts(3),
            next_sequence: 10,
            file: Some(file),
        })
    };
    let duplicate = write(5, &[7, 7]);
    let valid = write(6, &[7, 8]);
    let columnar = EngineConfig {
        test: TestHooks {
            columnar_tables: vec!["t".to_owned()],
            ..TestHooks::default()
        },
        maintenance: crate::Maintenance::Manual,
        ..EngineConfig::default()
    };
    for c in [&config, &columnar] {
        let Err(Error::CheckpointCorrupted { reason, .. }) = open(c, &duplicate) else {
            panic!("a duplicate primary key must fail the open");
        };
        assert!(reason.contains("duplicate"), "{reason}");
        let a = open(c, &valid).unwrap();
        assert_eq!(
            rizzdb_core::SnapshotInterval {
                lower: a.reader.lower(),
                upper: a.sink.applied_through()
            },
            rizzdb_core::SnapshotInterval {
                lower: ts(3),
                upper: ts(3)
            }
        );
        assert_eq!(a.durable.component(), Some(valid.clone()));
        assert_eq!(
            crate::table::read_all(&*a.reader, ts(3), locks::WORK_BOUND)
                .unwrap()
                .len(),
            2
        );
        assert_eq!(a.sink.allocate_sequence(), 10);
    }
}

/// Review 13a-2, 13a-2.6: the install assertion (release builds too) rejects a full-state
/// entry without a file and one naming a file neither in the current manifest nor written
/// by the checkpoint; it accepts a carried file and a new one.
#[test]
fn the_install_assertion_rejects_entries_without_a_written_file() {
    use rizzdb_log::files::{FileId, FileRef};
    use rizzdb_log::manifest::FullStateEntry;
    let e = engine_with_table(EngineConfig {
        row_storage: RowStorage::Reference,
        maintenance: crate::Maintenance::Manual,
        ..EngineConfig::default()
    });
    e.checkpoint().unwrap();
    let current = e.current_manifest();
    let TableComponent::FullState(carried) = current.tables[&TableId::ZERO] else {
        panic!("full-state")
    };
    let entry = |file| TableComponent::FullState(FullStateEntry { file, ..carried });
    let created = std::collections::BTreeSet::from([FileId(9_999)]);
    let check = |c: &TableComponent| {
        check_full_state_file("MANIFEST-x", TableId::ZERO, c, &current, &created)
    };
    let reason = |r: Result<()>| match r {
        Err(Error::CheckpointCorrupted { reason, .. }) => reason,
        other => panic!("{other:?}"),
    };
    assert!(reason(check(&entry(None))).contains("without a file"));
    let stranger = FileRef {
        id: FileId(777),
        len: 48,
        footer_crc: 1,
    };
    assert!(reason(check(&entry(Some(stranger)))).contains("neither in the current"));
    assert_eq!(check(&entry(carried.file)), Ok(()));
    let new = FileRef {
        id: FileId(9_999),
        ..stranger
    };
    assert_eq!(check(&entry(Some(new))), Ok(()));
}

/// Dirty tracking (Phase 13a spec): a table without an entry or with an entry without a
/// file (the entry type keeps the case, Phase 19) is dirty without mutations; after an
/// install it is clean until a mutation is applied above its `replay_from`.
#[test]
fn dirty_tracking_follows_mutations_and_installs() {
    use rizzdb_log::manifest::FullStateEntry;
    let e = engine_with_table(EngineConfig {
        row_storage: RowStorage::Reference,
        maintenance: crate::Maintenance::Manual,
        ..EngineConfig::default()
    });
    let a = e.table(TableId::ZERO).unwrap().durable.clone();
    assert_eq!(a.component(), None);
    assert!(a.needs_write());
    e.checkpoint().unwrap();
    let installed = a.component().unwrap();
    assert_eq!(installed.replay_from(), e.visible_ts());
    assert!(!a.needs_write());
    let ts = e.visible_ts();
    let section = e.commit_section().unwrap();
    assert!(!a.begin_checkpoint(ts, 0).dirty);
    drop(section);
    let mut tx = e.begin();
    tx.insert(TableId::ZERO, Row::new(vec![Value::Int64(1)]))
        .unwrap();
    let committed = tx.commit().unwrap().unwrap();
    assert!(a.begin_checkpoint(committed, 1).dirty);
    // An entry without a file needs a write although nothing was applied.
    let TableComponent::FullState(entry) = installed else {
        panic!()
    };
    let without = TableComponent::FullState(FullStateEntry {
        file: None,
        replay_from: committed,
        ..entry
    });
    a.installed(&without);
    assert!(a.needs_write());
    assert!(a.begin_checkpoint(committed, 1).dirty);
}

/// Lock ranks (review 13a-2.7): an acquisition below the highest held rank panics in debug
/// builds, an equal one only at the authority and leaf ranks is allowed; the manifest mutex
/// is never taken with the commit mutex held (review 13a-8).
#[test]
#[cfg(debug_assertions)]
fn lock_ranks_are_checked_in_debug_builds() {
    {
        let _a = ranked(rank::AUTHORITY);
        let _b = ranked(rank::AUTHORITY);
        let _leaf = ranked(rank::LEAF);
    }
    let e = engine_with_table(EngineConfig {
        maintenance: crate::Maintenance::Manual,
        ..EngineConfig::default()
    });
    let below = std::panic::catch_unwind(|| {
        let _manifest = ranked(rank::MANIFEST);
        let _commit = ranked(rank::COMMIT);
    });
    assert!(below.is_err(), "rank 4 after rank 6");
    let equal = std::panic::catch_unwind(|| {
        let _a = ranked(rank::COMMIT);
        let _b = ranked(rank::COMMIT);
    });
    assert!(equal.is_err(), "equal rank 4");
    let manifest = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _commit = ranked(rank::COMMIT);
        let _ = crate::authority::lock_manifest(&e.checkpoint.manifest);
    }));
    assert!(manifest.is_err(), "manifest mutex under the commit mutex");
    // The stack is empty again after the unwinds: a normal checkpoint works.
    e.checkpoint().unwrap();
}

/// `gc()` publishes the version horizon it pruned the authorities at (Phase 11 spec, GC);
/// it never moves back.
#[test]
fn gc_publishes_the_version_horizon() {
    let e = engine_with_table(EngineConfig {
        maintenance: crate::Maintenance::Manual,
        ..EngineConfig::default()
    });
    let put = |k| {
        let mut tx = e.begin();
        tx.insert(TableId::ZERO, Row::new(vec![Value::Int64(k)]))
            .unwrap();
        tx.commit().unwrap().unwrap()
    };
    let load = || Timestamp::new(e.snapshots.version_horizon.load(Ordering::Acquire));
    assert_eq!(load(), Timestamp::ZERO, "nothing pruned yet");
    let pinned = put(1);
    let pin = e.begin_read_only();
    put(2);
    assert_eq!(e.gc().horizon, pinned);
    assert_eq!(load(), pinned);
    drop(pin);
    let visible = put(3);
    assert_eq!(e.gc().horizon, visible);
    assert_eq!(load(), visible);
}

/// Waiting while another caller holds the maintenance mutex must wait for it instead of
/// counting the busy mutex as idle maintenance (Phase 4 code review).
#[test]
fn waiting_during_a_concurrent_maintenance_round() {
    let e = Engine::create(
        std::sync::Arc::new(rizzdb_log::SimVfs::new(1)),
        EngineConfig {
            maintenance: crate::Maintenance::Manual,
            ..EngineConfig::default()
        },
    )
    .unwrap();
    e.create_table(TableDefInput {
        name: "t".to_owned(),
        columns: vec![ColumnDef {
            name: "k".to_owned(),
            data_type: DataType::Int64,
            nullable: false,
        }],
        primary_key: vec![ColumnId::ZERO],
    })
    .unwrap();
    let (p, _) = e.create_index("i", TableId::ZERO, ColumnId::ZERO).unwrap();
    let mut tx = e.begin();
    tx.insert(TableId::ZERO, Row::new(vec![Value::Int64(1)]))
        .unwrap();
    tx.commit().unwrap();
    let held = std::sync::Barrier::new(2);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            let mutex = e.rep_mutex(RepId::Index(p)).unwrap();
            let _guard = mutex.lock().unwrap();
            held.wait();
            std::thread::sleep(std::time::Duration::from_millis(50));
        });
        held.wait();
        assert!(e.wait_for_index(p, e.visible_ts(), std::time::Duration::from_secs(1)));
    });
}
