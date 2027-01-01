//! `SimVfs` crash at every operation index of a
//! checkpoint that writes two index files, of a checkpoint that turns a representation
//! `rebuild-required`, of a checkpoint that raises the representations' `replay_from` without
//! writing, and of a recovery that loads both files, replays a tail,
//! settles a loaded dirty set and re-persists while rule A holds its LSM table below the
//! representations. After every crash the recovery equals the model (the operation changes no
//! rows), loads exactly the representations the durable manifest persisted, never falls back
//! for a file check, a read error, a replay panic or error or a settle read error, and the
//! representations answer forced queries like the row store; the next recovery that writes a
//! manifest leaves exactly the referenced files (ADR-0035).

#![allow(clippy::unwrap_used)]

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use rizzdb_core::{
    ColumnDef, ColumnId, DataType, IndexId, Row, TableDefInput, TableId, Timestamp, Value,
};
use rizzdb_log::manifest::{RepKey, TableComponent};
use rizzdb_log::{DurableConfig, SimVfs, Vfs};
use rizzdb_txn::{Engine, EngineConfig, EngineInner, LsmConfig, RepId, RowStorage, TestHooks};

const WAIT: Duration = Duration::from_secs(10);
const I: IndexId = IndexId::new(2);
const J: IndexId = IndexId::new(3);
const KI: RepKey = RepKey::Index(I);
const KJ: RepKey = RepKey::Index(J);

fn table(name: &str) -> TableDefInput {
    let col = |name: &str| ColumnDef {
        name: name.to_owned(),
        data_type: DataType::Int64,
        nullable: false,
    };
    TableDefInput {
        name: rizzdb_core::ObjectName::in_public(name),
        columns: vec![col("k"), col("v")],
        primary_key: vec![ColumnId::ZERO],
    }
}

fn row(k: i64, v: i64) -> Row {
    Row::new(vec![Value::Int64(k), Value::Int64(v)])
}

/// LSM tables with a memtable large enough that a checkpoint keeps it in the WAL (rule A
/// holds the table below the representations), 1 KiB WAL segments, small work batches (the
/// checkpoint reads in many chunks) and an optional injected representation panic.
fn config(inject: Option<(RepId, Timestamp)>) -> EngineConfig {
    EngineConfig {
        row_storage: RowStorage::Lsm,
        durable: DurableConfig {
            segment_size: 1_024,
            ..DurableConfig::default()
        },
        lsm: LsmConfig {
            memory_budget: 1 << 20,
            block_bytes: 256,
            run_target_bytes: 2_048,
            checkpoint_wal_bytes: 64 << 20,
            ..LsmConfig::default()
        }
        .with_memtable_bytes(1 << 20),
        test: TestHooks {
            work_batch: 16,
            inject_rep_panic: inject,
            ..TestHooks::default()
        },
        maintenance: rizzdb_txn::Maintenance::Manual,
        ..EngineConfig::default()
    }
}

fn shared(vfs: &SimVfs) -> Arc<dyn Vfs> {
    Arc::new(vfs.clone())
}

/// Upserts rows `keys` of `t` with value `v` in one commit; returns its timestamp.
fn put(e: &EngineInner, t: TableId, keys: std::ops::Range<i64>, v: i64) -> Timestamp {
    let mut tx = e.begin();
    for k in keys {
        match tx.get_by_pk(t, &[Value::Int64(k)]).unwrap() {
            Some((id, _)) => tx.update(t, id, row(k, v)).unwrap(),
            None => drop(tx.insert(t, row(k, v)).unwrap()),
        }
    }
    tx.commit().unwrap().unwrap()
}

fn rows_of(e: &EngineInner, t: TableId) -> Vec<(i64, i64)> {
    e.begin_read_only()
        .scan(t)
        .unwrap()
        .into_iter()
        .map(|(_, r)| match r.values() {
            [Value::Int64(k), Value::Int64(v)] => (*k, *v),
            other => panic!("{other:?}"),
        })
        .collect()
}

/// Waits until both indexes cover `visible_ts` (no executor: maintenance runs in the waits).
fn attach(e: &EngineInner) {
    let ts = e.visible_ts();
    assert!(e.wait_for_index(I, ts, WAIT));
    assert!(e.wait_for_index(J, ts, WAIT));
}

fn seg_entry(e: &EngineInner, idx: IndexId) -> rizzdb_log::manifest::IndexSegmentsEntry {
    e.current_manifest().index_segments[&idx].clone()
}

/// The representations the durable manifest of `vfs` persisted.
fn persisted_entries(vfs: &SimVfs) -> BTreeSet<RepKey> {
    rizzdb_txn::testing::persisted_derived(&shared(vfs)).unwrap()
}

/// Rows of `t` and `u` the recovery must hold.
struct Expected {
    t: Vec<(i64, i64)>,
    u: Vec<(i64, i64)>,
}

/// A database with tables `t` (rows 0..40) and `u` (rows 0..5), the indexes `I (v)` and
/// `J (k)` on `t`, attached, and one checkpoint that persisted both.
fn base(seed: u64, inject: Option<(RepId, Timestamp)>) -> (SimVfs, Engine, TableId, TableId) {
    let vfs = SimVfs::new(seed);
    let e = Engine::create(shared(&vfs), config(inject)).unwrap();
    let (t, _) = e.create_table(table("t")).unwrap();
    let (u, _) = e.create_table(table("u")).unwrap();
    put(&e, t, 0..40, 0);
    put(&e, u, 0..5, 0);
    e.create_index("i", t, ColumnId::new(1)).unwrap();
    e.create_index("j", t, ColumnId::ZERO).unwrap();
    attach(&e);
    e.checkpoint().unwrap();
    assert!(seg_entry(&e, I).base.is_some());
    assert!(seg_entry(&e, J).base.is_some());
    (vfs, e, t, u)
}

/// Exit criterion 5's forbidden fallbacks ([`rizzdb_txn::testing::CONTENT_FALLBACKS`]).
fn assert_no_content_fallback(e: &EngineInner, what: &str) {
    let fallbacks = rizzdb_txn::testing::content_fallbacks(e.recovery_report());
    assert!(fallbacks.is_empty(), "{what}: rebuilt: {fallbacks:?}");
}

/// Checks a recovered engine: the expected rows, the persisted representations loaded and
/// attached at open, no forbidden fallback, and both representations answering like the row
/// store (the others after their rebuild).
fn check(e: &EngineInner, persisted: &BTreeSet<RepKey>, expected: &Expected, what: &str) {
    let tx = e.begin_read_only();
    let (t, u) = (
        tx.table(&rizzdb_core::ObjectName::in_public("t")).unwrap(),
        tx.table(&rizzdb_core::ObjectName::in_public("u")).unwrap(),
    );
    drop(tx);
    assert_eq!(rows_of(e, t), expected.t, "{what}: t");
    assert_eq!(rows_of(e, u), expected.u, "{what}: u");
    assert_no_content_fallback(e, what);
    let r = e.recovery_report();
    let loaded: BTreeSet<RepKey> = r.derived_loaded.iter().copied().collect();
    assert_eq!(&loaded, persisted, "{what}: {:?}", r.derived_rebuilt);
    let ts = e.visible_ts();
    for (key, i) in [(KI, I), (KJ, J)] {
        if loaded.contains(&key) {
            assert_eq!(
                e.index_lifecycle(i),
                Some(rizzdb_txn::Lifecycle::Attached),
                "{what}: {key:?}"
            );
            assert_eq!(
                e.index_coverage(i).map(|c| c.upper),
                Some(ts),
                "{what}: {key:?}"
            );
        }
    }
    attach(e);
    let tx = e.begin_read_only();
    for v in 0..12 {
        let v = Value::Int64(v);
        assert_eq!(
            tx.index_lookup(I, &v).unwrap(),
            tx.lookup_by_scan(I, &v).unwrap(),
            "{what}: index lookup of {v:?}"
        );
    }
    for k in [0, 7, 39, 100] {
        let k = Value::Int64(k);
        assert_eq!(
            tx.index_lookup(J, &k).unwrap(),
            tx.lookup_by_scan(J, &k).unwrap(),
            "{what}: index lookup of key {k:?}"
        );
    }
}

/// Exactly the id-named files the manifest references remain.
fn assert_exact_directory(vfs: &SimVfs, e: &EngineInner, what: &str) {
    let referenced: BTreeSet<String> = e
        .current_manifest()
        .files()
        .map(|(kind, f)| rizzdb_log::files::file_name(f.id, kind))
        .collect();
    for name in vfs.list().unwrap() {
        if rizzdb_log::files::parse_file_name(&name).is_some() {
            assert!(
                referenced.contains(&name),
                "{what}: unreferenced file {name}"
            );
        }
    }
}

/// The fixture of a case: the file system, the engine (`None` when the operation is the
/// recovery itself) and the rows.
type Fixture = (SimVfs, Option<Engine>, Expected);

/// Runs `op` on a fresh `fixture()` with a halt after every operation index (and once
/// without), crashes, recovers and [`check`]s; then a commit, a second recovery (checked
/// again with the newly durable manifest's entries) and a flushing checkpoint, after which
/// exactly the referenced files remain. Returns the operation count.
fn crash_at_every_operation(
    what: &str,
    fixture: &dyn Fn() -> Fixture,
    op: &dyn Fn(&SimVfs, Option<Engine>),
) -> u64 {
    let (vfs, e, _) = fixture();
    let start = vfs.ops();
    op(&vfs, e);
    let total = vfs.ops() - start;
    assert!(total >= 5, "{what}: {total} operations");
    for k in 0..=total {
        let what = format!("{what}: op {k} of {total}");
        let (vfs, e, expected) = fixture();
        vfs.halt_after(k);
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| op(&vfs, e)));
        assert!(r.is_ok(), "{what}: panicked");
        let crashed = vfs.crash(k);
        let persisted = persisted_entries(&crashed);
        let e = Engine::open(shared(&crashed), config(None)).unwrap();
        check(&e, &persisted, &expected, &what);
        // The second recovery, after one more commit to `t` (a tail to replay).
        let t = e
            .begin_read_only()
            .table(&rizzdb_core::ObjectName::in_public("t"))
            .unwrap();
        put(&e, t, 100..101, 1);
        let expected = Expected {
            t: rows_of(&e, t),
            u: expected.u,
        };
        drop(e);
        let crashed = crashed.crash(k + 1);
        let persisted = persisted_entries(&crashed);
        let e = Engine::open(shared(&crashed), config(None)).unwrap();
        check(
            &e,
            &persisted,
            &expected,
            &format!("{what}: second recovery"),
        );
        e.checkpoint_flushing().unwrap();
        assert_exact_directory(&crashed, &e, &what);
    }
    eprintln!("{what}: {total} crash points");
    total
}

fn expected(e: &EngineInner, t: TableId, u: TableId) -> Expected {
    Expected {
        t: rows_of(e, t),
        u: rows_of(e, u),
    }
}

/// A checkpoint that writes new delta segments for both indexes (`put` inserts new keys so both
/// `I (v)` and `J (k)` change since the base checkpoint).
#[test]
fn a_checkpoint_writing_both_files_crashed_at_every_operation() {
    let fixture = || {
        let (vfs, e, t, u) = base(1, None);
        for k in 40..60 {
            put(&e, t, k..k + 1, k % 7 + 1);
        }
        let exp = expected(&e, t, u);
        (vfs, Some(e), exp)
    };
    let (_, e, _) = fixture();
    let e = e.unwrap();
    let before = e.checkpoint_stats();
    let old = (seg_entry(&e, I), seg_entry(&e, J));
    e.checkpoint_flushing().unwrap();
    let after = e.checkpoint_stats();
    assert!(
        after.index_bytes > before.index_bytes,
        "index segment files were written"
    );
    let new = (seg_entry(&e, I), seg_entry(&e, J));
    assert!(
        new.0.base != old.0.base || new.0.deltas != old.0.deltas,
        "index I wrote a new segment"
    );
    assert!(
        new.1.base != old.1.base || new.1.deltas != old.1.deltas,
        "index J wrote a new segment"
    );
    drop(e);
    crash_at_every_operation("checkpoint writing two .seg", &fixture, &|_, e| {
        let _ = e.unwrap().checkpoint_flushing();
    });
}

/// A checkpoint that raises both representations' `replay_from` without writing (only the
/// unrelated table `u` committed since the base checkpoint).
#[test]
fn a_checkpoint_raising_crashed_at_every_operation() {
    let fixture = || {
        let (vfs, e, t, u) = base(3, None);
        for k in 0..10 {
            put(&e, u, k..k + 1, k);
        }
        let exp = expected(&e, t, u);
        (vfs, Some(e), exp)
    };
    let (_, e, _) = fixture();
    let e = e.unwrap();
    let old = (seg_entry(&e, I), seg_entry(&e, J));
    let before = e.checkpoint_stats();
    e.checkpoint_flushing().unwrap();
    let new = (seg_entry(&e, I), seg_entry(&e, J));
    assert_eq!(
        (new.0.base, &new.0.deltas, new.1.base, &new.1.deltas),
        (old.0.base, &old.0.deltas, old.1.base, &old.1.deltas),
        "segment files kept"
    );
    assert!(new.0.replay_from > old.0.replay_from && new.1.replay_from > old.1.replay_from);
    let after = e.checkpoint_stats();
    assert_eq!(after.index_bytes, before.index_bytes, "nothing written");
    drop(e);
    crash_at_every_operation("checkpoint raising both", &fixture, &|_, e| {
        let _ = e.unwrap().checkpoint_flushing();
    });
}

/// A recovery that loads both segmented indexes, replays a tail into them, and re-persists,
/// with rule A holding the LSM table `t` below the representations.
#[test]
fn a_recovery_loading_replaying_settling_repersisting_crashed_at_every_operation() {
    let fixture = || {
        let vfs = SimVfs::new(4);
        let e = Engine::create(shared(&vfs), config(None)).unwrap();
        let (t, _) = e.create_table(table("t")).unwrap();
        let (u, _) = e.create_table(table("u")).unwrap();
        put(&e, t, 0..40, 0);
        put(&e, u, 0..5, 0);
        e.checkpoint().unwrap();
        put(&e, t, 40..50, 0);
        e.create_index("i", t, ColumnId::new(1)).unwrap();
        e.create_index("j", t, ColumnId::ZERO).unwrap();
        attach(&e);
        for k in 0..15 {
            put(&e, t, k..k + 1, k % 5 + 1);
        }
        e.checkpoint().unwrap();
        let m = e.current_manifest();
        let rep_from = m.index_segments[&I].replay_from;
        assert!(
            m.index_segments.contains_key(&J),
            "the second index persisted"
        );
        let TableComponent::Lsm(entry) = &m.tables[&t] else {
            panic!("an LSM table")
        };
        assert!(
            entry.replay_from < rep_from,
            "rule A holds t below the index"
        );
        // The tail.
        for k in 15..25 {
            put(&e, t, k..k + 1, k % 5 + 6);
        }
        let exp = expected(&e, t, u);
        drop(e);
        (vfs, None, exp)
    };
    let (vfs, _, _) = fixture();
    let e = Engine::open(shared(&vfs), config(None)).unwrap();
    let r = e.recovery_report();
    assert_eq!(r.derived_loaded, [KI, KJ]);
    assert!(r.replayed > 0, "a tail replayed");
    assert!(r.checkpointed, "re-persisted");
    drop(e);
    crash_at_every_operation(
        "recovery loading, replaying, re-persisting",
        &fixture,
        &|vfs, _| {
            let _ = Engine::open(shared(vfs), config(None));
        },
    );
}

/// Space-capped `ENOSPC` regression test mirroring `scripts/verify-blackbox.py`'s `enospc`:
/// fills a 32 MiB quota with random 3 KiB full-text rows (background maintenance and WAL
/// preallocation active), crashes, frees 16 MiB (48 MiB total quota), and verifies `Engine::open`
/// recovers every acknowledged row and answers FTS queries without hitting `ENOSPC`.
#[test]
fn fts_segments_enospc_crash_and_recovery_with_16m_headroom() {
    let vfs = SimVfs::new(0xE05C);
    vfs.set_max_bytes(Some(32 << 20));
    let shared_vfs: Arc<dyn Vfs> = Arc::new(vfs.clone());
    let cfg = EngineConfig {
        row_storage: RowStorage::Lsm,
        maintenance: rizzdb_txn::Maintenance::Background { workers: 2 },
        wal_preallocation: rizzdb_txn::WalPreallocation::On,
        lsm: LsmConfig {
            stall_timeout: Duration::from_millis(200),
            ..LsmConfig::standard()
        },
        ..EngineConfig::default()
    };
    let engine = Engine::create(Arc::clone(&shared_vfs), cfg.clone()).unwrap();
    let (t, _) = engine
        .create_table(TableDefInput {
            name: rizzdb_core::ObjectName::in_public("big"),
            columns: vec![
                ColumnDef {
                    name: "id".to_owned(),
                    data_type: DataType::Int64,
                    nullable: false,
                },
                ColumnDef {
                    name: "pad".to_owned(),
                    data_type: DataType::Text,
                    nullable: false,
                },
            ],
            primary_key: vec![ColumnId::new(0)],
        })
        .unwrap();
    engine
        .create_fulltext_index("big_fts", t, vec![ColumnId::new(1)])
        .unwrap();

    let alphabet = b"abcdefghij ";
    let mut rng_state: u64 = 0x1234_5678_9ABC_DEF0;
    let mut acked: Vec<i64> = Vec::new();
    let mut first_err: Option<i64> = None;
    for i in 0..40_000_i64 {
        let mut pad = String::with_capacity(3020);
        for _ in 0..3000 {
            rng_state = rng_state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            let ch = alphabet[(rng_state >> 33) as usize % alphabet.len()] as char;
            pad.push(ch);
        }
        pad.push_str(&format!(" marker{i}"));
        let mut tx = engine.begin();
        let res = tx
            .insert(t, Row::new(vec![Value::Int64(i), Value::text(&pad)]))
            .and_then(|_| tx.commit());
        match res {
            Ok(_) => acked.push(i),
            Err(_) => {
                first_err.get_or_insert(i);
                if i > first_err.unwrap() + 10 {
                    break;
                }
            }
        }
    }
    assert!(first_err.is_some(), "32 MiB quota must eventually fill");
    let crashed = vfs.crash(0xE05D);
    drop(engine);

    // Free 16 MiB (48 MiB total), matching `verify-blackbox.py`'s `enospc` scenario.
    crashed.set_max_bytes(Some(48 << 20));
    let reopened = Engine::open(Arc::new(crashed.clone()), cfg)
        .expect("Engine::open must recover within 16 MiB headroom after ENOSPC crash");

    let tx = reopened.begin_read_only();
    let mut seen = std::collections::BTreeSet::new();
    let mut after = None;
    loop {
        let chunk = tx.scan_chunk(t, after, 1024).unwrap();
        for (_, _, row) in &chunk.rows {
            if let Value::Int64(id) = row.values()[0] {
                seen.insert(id);
            }
        }
        match chunk.resume_after {
            Some(id) => after = Some(id),
            None => break,
        }
    }
    drop(tx);
    let lost: Vec<i64> = acked
        .iter()
        .copied()
        .filter(|id| !seen.contains(id))
        .collect();
    assert!(
        lost.is_empty(),
        "{} acknowledged rows lost, first {:?}",
        lost.len(),
        &lost[..lost.len().min(5)]
    );
    let hits = reopened.fts_search("big_fts", "marker5", 10).unwrap();
    let expect_hits = u64::from(seen.contains(&5));
    assert_eq!(hits.total_hits, expect_hits);
    let mut tx = reopened.begin();
    tx.insert(
        t,
        Row::new(vec![Value::Int64(-1), Value::text("after restart")]),
    )
    .unwrap();
    tx.commit().unwrap();
    // Lift the tight recovery quota before clean close (which flushes any in-memory FTS delta
    // kept resident during tight-disk recovery so its pinned WAL segments can then be reclaimed).
    crashed.set_max_bytes(None);
    reopened.close().unwrap();
}
