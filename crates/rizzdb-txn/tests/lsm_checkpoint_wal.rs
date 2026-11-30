//! Phase 13b work item 9 ("Write amplification with checkpoints", rule A) through the engine:
//! checkpoints keep small LSM memtables in the WAL, an idle table's `replay_from` follows the
//! checkpoints, `checkpoint_flushing` flushes every memtable, the WAL that memtables hold back
//! stays bounded with the checkpoint task (also when a table's first write comes late after a
//! checkpoint), and a crash at every operation of a checkpoint of a mixed database with a held
//! table, a table frozen by the WAL bound, a full-state table and a clean table recovers.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use rizzdb_core::{ColumnDef, ColumnId, DataType, Row, TableDefInput, TableId, Timestamp, Value};
use rizzdb_log::manifest::TableComponent;
use rizzdb_log::{DurableConfig, SimVfs, Vfs};
use rizzdb_txn::{Engine, EngineConfig, EngineInner, LsmConfig, RowStorage, SimClock};

fn table(name: &str) -> TableDefInput {
    TableDefInput {
        name: name.to_owned(),
        columns: vec![
            ColumnDef {
                name: "k".to_owned(),
                data_type: DataType::Int64,
                nullable: false,
            },
            ColumnDef {
                name: "v".to_owned(),
                data_type: DataType::Text,
                nullable: true,
            },
        ],
        primary_key: vec![ColumnId::ZERO],
    }
}

fn row(k: i64) -> Row {
    Row::new(vec![Value::Int64(k), Value::text(&format!("value-{k}"))])
}

/// Standard-sized memtables (nothing freezes on its own below the WAL bound), a `SimClock` and
/// the given WAL bound.
fn config(checkpoint_wal_bytes: u64, storage: RowStorage) -> EngineConfig {
    EngineConfig {
        row_storage: storage,
        clock: SimClock::new(),
        durable: DurableConfig {
            segment_size: 1_024,
            ..DurableConfig::default()
        },
        lsm: LsmConfig {
            memory_budget: 1 << 20,
            block_bytes: 256,
            run_target_bytes: 2_048,
            level_base_bytes: 4_096,
            l0_trigger: 2,
            checkpoint_wal_bytes,
            ..LsmConfig::standard()
        }
        .with_memtable_bytes(1 << 20),
        maintenance: rizzdb_txn::Maintenance::Manual,
        ..EngineConfig::default()
    }
}

fn shared(vfs: &SimVfs) -> Arc<dyn Vfs> {
    Arc::new(vfs.clone())
}

fn insert(e: &EngineInner, t: TableId, keys: std::ops::Range<i64>) {
    let mut tx = e.begin();
    for k in keys {
        tx.insert(t, row(k)).unwrap();
    }
    tx.commit().unwrap();
}

fn keys_of(e: &EngineInner, t: TableId) -> Vec<i64> {
    let tx = e.begin_read_only();
    tx.scan(t)
        .unwrap()
        .into_iter()
        .map(|(_, r)| match r.values()[0] {
            Value::Int64(k) => k,
            _ => panic!("int keys"),
        })
        .collect()
}

fn replay_from(e: &EngineInner, t: TableId) -> Timestamp {
    e.current_manifest().tables[&t].replay_from()
}

fn is_lsm(e: &EngineInner, t: TableId) -> bool {
    matches!(e.current_manifest().tables[&t], TableComponent::Lsm(_))
}

/// Bytes of WAL segments on disk.
fn wal_on_disk(vfs: &SimVfs) -> u64 {
    vfs.list()
        .unwrap()
        .iter()
        .filter(|n| n.starts_with("wal-"))
        .map(|n| vfs.open(n).unwrap().len().unwrap())
        .sum()
}

/// Rule A end to end: a checkpoint keeps a small memtable (entry unchanged, WAL kept, a reopen
/// replays it); a checkpoint at an unchanged state installs nothing; `checkpoint_flushing`
/// raises the entry to the checkpoint with a flush; an idle table's `replay_from` follows the
/// checkpoints.
#[test]
fn checkpoints_keep_small_memtables_and_follow_idle_tables() {
    let vfs = SimVfs::new(1);
    let cfg = config(64 << 20, RowStorage::Lsm);
    let e = Engine::create(shared(&vfs), cfg.clone()).unwrap();
    let (held, _) = e.create_table(table("held")).unwrap();
    let (idle, _) = e.create_table(table("idle")).unwrap();
    insert(&e, idle, 0..3);
    e.checkpoint().unwrap(); // the creating checkpoint freezes and flushes both
    let created = e.visible_ts();
    assert_eq!(replay_from(&e, held), created);
    assert_eq!(replay_from(&e, idle), created);

    insert(&e, held, 0..10);
    let flushes = e.lsm_stats().flushes;
    e.checkpoint().unwrap();
    let c = e.visible_ts();
    assert_eq!(e.current_manifest().checkpoint_ts, c);
    assert_eq!(
        replay_from(&e, held),
        created,
        "held: not raised past its memtable"
    );
    assert_eq!(replay_from(&e, idle), c, "idle: follows the checkpoint");
    assert_eq!(e.lsm_stats().flushes, flushes, "no flush");
    assert!(e.lsm_status(held).unwrap().active_since.is_some());
    let n = e.current_manifest().n;
    e.checkpoint().unwrap();
    assert_eq!(e.current_manifest().n, n, "an unchanged state: no install");

    // A reopen replays the held memtable from the WAL.
    drop(e);
    let e = Engine::open(shared(&vfs), cfg.clone()).unwrap();
    assert_eq!(keys_of(&e, held), (0..10).collect::<Vec<_>>());
    assert_eq!(keys_of(&e, idle), (0..3).collect::<Vec<_>>());
    // The re-persist names the replayed tail.
    assert_eq!(replay_from(&e, held), e.visible_ts());

    insert(&e, held, 10..20);
    let flushes = e.lsm_stats().flushes;
    e.checkpoint().unwrap();
    assert!(replay_from(&e, held) < e.visible_ts());
    e.checkpoint_flushing().unwrap();
    assert_eq!(replay_from(&e, held), e.visible_ts(), "flushed");
    assert_eq!(e.lsm_stats().flushes, flushes + 1);
    assert!(e.lsm_status(held).unwrap().active_since.is_none());
    drop(e);
    let e = Engine::open(shared(&vfs), cfg).unwrap();
    assert_eq!(keys_of(&e, held), (0..20).collect::<Vec<_>>());
}

/// The WAL bound with the checkpoint task (no executor: `maintain_storage` runs its steps), a
/// `SimClock` (no age flush) and a table whose single write comes right after each checkpoint
/// while another table writes heavily (the late first write of the review's finding 1): the
/// WAL on disk stays below `1.5 × checkpoint_wal_bytes` plus segments, and the trickling table
/// is flushed by the bound.
#[test]
fn the_wal_held_back_stays_bounded() {
    const BOUND: u64 = 16 << 10;
    let vfs = SimVfs::new(2);
    let cfg = config(BOUND, RowStorage::Lsm);
    let e = Engine::create(shared(&vfs), cfg).unwrap();
    let (heavy, _) = e.create_table(table("heavy")).unwrap();
    let (trickle, _) = e.create_table(table("trickle")).unwrap();
    e.checkpoint().unwrap();
    let segment = e.wal_segment_size();
    let mut checkpoints = e.lsm_stats().task_checkpoints;
    let mut mark = vfs.appended_bytes("wal-");
    let mut written = false;
    let mut max_wal = 0;
    let mut k = 0;
    let mut trickled = Vec::new();
    for _ in 0..4_000 {
        insert(&e, heavy, k..k + 4);
        k += 4;
        e.maintain_storage();
        let now = e.lsm_stats().task_checkpoints;
        if now > checkpoints {
            checkpoints = now;
            mark = vfs.appended_bytes("wal-");
            written = false;
        }
        // The trickling table's single write comes 0.6 of the bound after each checkpoint:
        // measured from that write, its memtable would be below half the bound at the next
        // checkpoint, while the WAL it holds back starts at the previous one.
        if !written && vfs.appended_bytes("wal-") - mark >= BOUND * 6 / 10 {
            insert(&e, trickle, k..k + 1);
            trickled.push(k);
            written = true;
        }
        max_wal = max_wal.max(wal_on_disk(&vfs));
    }
    assert!(checkpoints >= 10, "{checkpoints} task checkpoints");
    assert!(
        e.lsm_status(trickle)
            .unwrap()
            .row_runs
            .iter()
            .sum::<usize>()
            > 0,
        "the bound flushed the trickling table"
    );
    let limit = BOUND * 3 / 2 + 3 * segment;
    assert!(max_wal <= limit, "WAL on disk {max_wal} > {limit}");
    let bound_freezes = e.lsm_stats().wal_bound_freezes;
    assert!(bound_freezes >= 1, "frozen by the WAL bound");
    eprintln!(
        "max WAL on disk {max_wal} (limit {limit}), {checkpoints} task checkpoints, \
         {bound_freezes} WAL-bound freezes"
    );
    // A reopen after thousands of segment rollovers (code review of item 9, L5) replays the
    // held memtables from the retained WAL: every row is there.
    drop(e);
    let e = Engine::open(shared(&vfs), config(BOUND, RowStorage::Lsm)).unwrap();
    assert_eq!(keys_of(&e, heavy), (0..k).collect::<Vec<_>>());
    assert_eq!(keys_of(&e, trickle), trickled);
}

/// Code review of item 9 (L5): a checkpoint whose ticket keeps a table's memtable in the WAL
/// fails at another table's `write_checkpoint` (a read error): the held table's entry is
/// unchanged, the WAL segments holding its memtable are kept, and a reopen equals the model.
#[test]
fn a_failed_checkpoint_with_a_held_ticket_keeps_the_entry_and_the_wal() {
    let faults = rizzdb_txn::testing::ReadFaults::new("z");
    let mut cfg = config(64 << 20, RowStorage::Lsm);
    cfg.test.read_faults = Some(faults.clone());
    let vfs = SimVfs::new(4);
    let e = Engine::create(shared(&vfs), cfg.clone()).unwrap();
    let (held, _) = e.create_table(table("held")).unwrap();
    let (z, _) = e.create_table(table("z")).unwrap();
    insert(&e, held, 0..5);
    insert(&e, z, 0..5);
    e.checkpoint_flushing().unwrap();
    let entry = e.current_manifest().tables[&held].clone();
    // The held table's small memtable, spanning several segments.
    for k in 5..105 {
        insert(&e, held, k..k + 1);
    }
    let segments: Vec<String> = vfs
        .list()
        .unwrap()
        .into_iter()
        .filter(|n| n.starts_with("wal-"))
        .collect();
    assert!(segments.len() > 2, "{segments:?}");
    // `z` frozen: dirty, so its `write_checkpoint` runs and fails.
    insert(&e, z, 5..10);
    assert!(e.lsm_freeze(z).unwrap());
    let n = e.current_manifest().n;
    faults.fail_reads(true);
    assert!(e.checkpoint().is_err());
    faults.fail_reads(false);
    assert_eq!(e.current_manifest().n, n, "no manifest installed");
    assert_eq!(
        e.current_manifest().tables[&held],
        entry,
        "held entry unchanged"
    );
    let names = vfs.list().unwrap();
    for s in &segments {
        assert!(names.contains(s), "{s} kept");
    }
    assert!(
        e.lsm_status(held).unwrap().active_since.is_some(),
        "still held"
    );
    drop(e);
    let e = Engine::open(shared(&vfs.crash(4)), cfg).unwrap();
    assert_eq!(keys_of(&e, held), (0..105).collect::<Vec<_>>());
    assert_eq!(keys_of(&e, z), (0..10).collect::<Vec<_>>());
}

/// A mixed database: a full-state table `r` (created under the reference authority), and LSM
/// tables `held` (small memtable, kept in the WAL), `bound` (frozen by the WAL bound) and
/// `clean` (an entry, nothing new); between `held`'s `replay_from` and the checkpoint an index
/// and a new table are created (catalog records the reopen replays past `held`'s point).
fn mixed_fixture() -> (SimVfs, Engine, [TableId; 5], Vec<Vec<i64>>) {
    const BOUND: u64 = 16 << 10;
    let vfs = SimVfs::new(3);
    let e = Engine::create(shared(&vfs), config(BOUND, RowStorage::Reference)).unwrap();
    let (r, _) = e.create_table(table("r")).unwrap();
    insert(&e, r, 0..5);
    e.checkpoint().unwrap();
    drop(e);
    let e = Engine::open(shared(&vfs), config(BOUND, RowStorage::Lsm)).unwrap();
    let (held, _) = e.create_table(table("held")).unwrap();
    let (bound, _) = e.create_table(table("bound")).unwrap();
    let (clean, _) = e.create_table(table("clean")).unwrap();
    insert(&e, clean, 0..3);
    e.checkpoint_flushing().unwrap();
    // `held` writes more than the bound and flushes: its WAL position moves past `bound`'s.
    for k in 0..200 {
        insert(&e, held, k * 5..k * 5 + 5);
    }
    assert!(e.lsm_freeze(held).unwrap());
    assert!(e.lsm_flush(held).unwrap());
    insert(&e, bound, 0..4);
    insert(&e, held, 1_000..1_004);
    e.create_index("i", held, ColumnId::ZERO).unwrap();
    let (late, _) = e.create_table(table("late")).unwrap();
    insert(&e, late, 0..2);
    insert(&e, r, 5..8);
    let tables = [r, held, bound, clean, late];
    let expected = tables.iter().map(|t| keys_of(&e, *t)).collect();
    (vfs, e, tables, expected)
}

/// Crash at every operation of the mixed checkpoint (work item 9's crash row): recovery equals
/// the state before it, and a second recovery leaves exactly the referenced run files.
#[test]
fn a_checkpoint_with_a_held_table_crashed_at_every_operation() {
    let cfg = config(16 << 10, RowStorage::Lsm);
    let (vfs, e, [_, held, bound, clean, late], _) = mixed_fixture();
    let start = vfs.ops();
    let held_from = replay_from(&e, held);
    let bound_freezes = e.lsm_stats().wal_bound_freezes;
    e.checkpoint().unwrap();
    assert_eq!(
        e.lsm_stats().wal_bound_freezes,
        bound_freezes + 1,
        "`bound` is frozen by the WAL bound (code review of item 9, L5)"
    );
    let total = vfs.ops() - start;
    let c = e.current_manifest().checkpoint_ts;
    assert_eq!(c, e.visible_ts());
    assert_eq!(replay_from(&e, held), held_from, "held");
    assert_eq!(replay_from(&e, bound), c, "frozen by the bound");
    assert_eq!(replay_from(&e, clean), c);
    assert!(is_lsm(&e, late) && replay_from(&e, late) == c, "created");
    drop(e);
    eprintln!("{total} operations");
    for k in 0..=total {
        let (vfs, e, tables, expected) = mixed_fixture();
        vfs.halt_after(k);
        let _ = e.checkpoint();
        drop(e);
        let crashed = vfs.crash(k);
        let e = Engine::open(shared(&crashed), cfg.clone()).unwrap();
        let got: Vec<Vec<i64>> = tables.iter().map(|t| keys_of(&e, *t)).collect();
        assert_eq!(got, expected, "op {k}");
        insert(&e, held, 5_000..5_001);
        e.checkpoint_flushing().unwrap();
        drop(e);
        let e = Engine::open(shared(&crashed), cfg.clone()).unwrap();
        assert_eq!(keys_of(&e, held).len(), expected[1].len() + 1, "op {k}");
        let referenced: std::collections::BTreeSet<String> = e
            .current_manifest()
            .files()
            .map(|(kind, f)| rizzdb_log::files::file_name(f.id, kind))
            .collect();
        // A recovery that writes no manifest keeps the orphans and reports them (the next one
        // that writes one deletes them). Phase 20: a clean close seals the WAL, so the reopen
        // replays nothing and no longer extends the lease (which wrote a manifest before).
        let kept = &e.recovery_report().orphans_kept;
        for name in crashed.list().unwrap() {
            if name.ends_with(".run") {
                assert!(
                    referenced.contains(&name) || kept.contains(&name),
                    "op {k}: unreferenced and unreported {name}"
                );
            }
        }
    }
}
