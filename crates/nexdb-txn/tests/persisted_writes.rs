//! Phase 14 work item 5b: representation files written by checkpoints. `CheckpointStats`
//! counts the bytes of every segment and index file (and the system and table files) exactly
//! as they are on disk while two threads commit; `Engine::representation_bytes` reports the
//! attached representations. Content equality (exit criterion 2) is checked here after every
//! checkpoint with concurrent commits, in `checkpoint.rs` (randomized histories, commits
//! interleaved with the writes) and in `persisted_decisions.rs`.

#![allow(clippy::disallowed_methods, clippy::unwrap_used)] // test threads commit

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use nexdb_core::{
    ColumnDef, ColumnId, DataType, IndexId, ProjectionId, Row, TableDefInput, TableId, Value,
};
use nexdb_log::checkpoint::CheckpointStats;
use nexdb_log::files::{FileKind, file_name};
use nexdb_log::{SimVfs, Vfs};
use nexdb_txn::testing::{ShadowValidator, check_derived_files_with};
use nexdb_txn::{Engine, EngineConfig, EngineInner, RowStorage};
use rand::{Rng, SeedableRng};
use rand_chacha::ChaCha8Rng;

const WAIT: Duration = Duration::from_secs(10);

/// `t (k Int64 PK, v Int64, s Text)`: a projection of every column (two writer passes, a
/// dictionary) and an index on `v`.
fn table() -> TableDefInput {
    let col = |name: &str, data_type| ColumnDef {
        name: name.to_owned(),
        data_type,
        nullable: false,
    };
    TableDefInput {
        name: "t".to_owned(),
        columns: vec![
            col("k", DataType::Int64),
            col("v", DataType::Int64),
            col("s", DataType::Text),
        ],
        primary_key: vec![ColumnId::ZERO],
    }
}

fn row(k: i64, v: i64) -> Row {
    Row::new(vec![
        Value::Int64(k),
        Value::Int64(v),
        Value::text(&format!("s{}", v % 7)),
    ])
}

/// One upsert or delete of a random key of `t` (one commit).
fn random_commit(e: &EngineInner, t: TableId, rng: &mut ChaCha8Rng) {
    let k = rng.random_range(0..200);
    let mut tx = e.begin();
    match tx.get_by_pk(t, &[Value::Int64(k)]).unwrap() {
        Some((id, _)) if rng.random_bool(0.2) => tx.delete(t, id).unwrap(),
        Some((id, _)) => tx.update(t, id, row(k, rng.random_range(0..50))).unwrap(),
        None => {
            tx.insert(t, row(k, rng.random_range(0..50))).unwrap();
        }
    }
    // A commit can conflict with the other thread's; it is retried by the next call.
    let _ = tx.commit();
}

/// Bytes per file kind of `files` (on-disk lengths).
fn on_disk(vfs: &SimVfs, files: &[(FileKind, nexdb_log::files::FileRef)]) -> BTreeMap<String, u64> {
    let mut out = BTreeMap::new();
    for (kind, file) in files {
        let len = vfs.open(&file_name(file.id, *kind)).unwrap().len().unwrap();
        assert_eq!(
            len, file.len,
            "{kind:?} {}: the reference's length",
            file.id.0
        );
        *out.entry(kind.ext().to_owned()).or_default() += len;
    }
    out
}

/// Bytes per file kind counted by the checkpointer between two snapshots.
fn counted(after: &CheckpointStats, before: &CheckpointStats) -> BTreeMap<String, u64> {
    [
        (FileKind::System, after.system_bytes - before.system_bytes),
        (FileKind::Table, after.table_bytes - before.table_bytes),
        (FileKind::Run, after.run_bytes - before.run_bytes),
        (
            FileKind::Segment,
            after.segment_bytes - before.segment_bytes,
        ),
        (FileKind::Index, after.index_bytes - before.index_bytes),
    ]
    .into_iter()
    .filter(|(_, n)| *n > 0)
    .map(|(k, n)| (k.ext().to_owned(), n))
    .collect()
}

/// Exit criterion 7's instrumentation (test plan: "`CheckpointStats` bytes per kind equal the
/// sizes of the files on disk after checkpoints taken while two threads commit"): after every
/// checkpoint, the bytes the checkpointer counted per kind since the previous one equal the
/// on-disk lengths of the files the new manifest references for the first time. Plain and
/// flushing checkpoints alternate, so representations are written, kept and raised.
#[test]
fn checkpoint_stats_equal_the_files_on_disk_while_two_threads_commit() {
    let vfs = SimVfs::new(5);
    let config = EngineConfig {
        row_storage: RowStorage::Reference,
        ..EngineConfig::default()
    };
    let e = Engine::create(Arc::new(vfs.clone()), config.clone()).unwrap();
    let (t, _) = e.create_table(table()).unwrap();
    let mut rng = ChaCha8Rng::seed_from_u64(5);
    for _ in 0..100 {
        random_commit(&e, t, &mut rng);
    }
    e.create_projection(
        "p",
        t,
        vec![ColumnId::ZERO, ColumnId::new(1), ColumnId::new(2)],
    )
    .unwrap();
    e.create_index("i", t, ColumnId::new(1)).unwrap();
    assert!(e.wait_for_coverage(ProjectionId::ZERO, e.visible_ts(), WAIT));
    assert!(e.wait_for_index(IndexId::ZERO, e.visible_ts(), WAIT));

    let mut validator = ShadowValidator::attach_with_history(&e).unwrap();
    let mut checked = 0;
    let mut seen: BTreeSet<_> = e.current_manifest().files().map(|(_, f)| f.id).collect();
    let mut stats = e.checkpoint_stats();
    let stop = AtomicBool::new(false);
    let commits = AtomicU64::new(0);
    let mut totals: BTreeMap<String, u64> = BTreeMap::new();
    std::thread::scope(|s| {
        for seed in [1, 2] {
            let (e, stop, commits) = (&e, &stop, &commits);
            s.spawn(move || {
                let mut rng = ChaCha8Rng::seed_from_u64(seed);
                while !stop.load(Ordering::Relaxed) {
                    random_commit(e, t, &mut rng);
                    commits.fetch_add(1, Ordering::Relaxed);
                }
            });
        }
        // Stops the committers also when an assertion below fails (else the scope would wait
        // for them forever).
        struct Stop<'a>(&'a AtomicBool);
        impl Drop for Stop<'_> {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Relaxed);
            }
        }
        let _stop = Stop(&stop);
        for i in 0..24 {
            // Let the committers move between checkpoints.
            let mark = commits.load(Ordering::Relaxed);
            while commits.load(Ordering::Relaxed) < mark + 20 {
                std::thread::yield_now();
            }
            if i % 3 == 0 {
                e.checkpoint_flushing().unwrap();
            } else {
                e.checkpoint().unwrap();
            }
            let new: Vec<_> = e
                .current_manifest()
                .files()
                .filter(|(_, f)| seen.insert(f.id))
                .collect();
            let now = e.checkpoint_stats();
            let disk = on_disk(&vfs, &new);
            assert_eq!(counted(&now, &stats), disk, "checkpoint {i}");
            for (k, n) in disk {
                *totals.entry(k).or_default() += n;
            }
            stats = now;
            // Content equality with concurrent commits: every file holds the state at its
            // `written_at`.
            validator.drain();
            let vfs: Arc<dyn Vfs> = Arc::new(vfs.clone());
            checked += check_derived_files_with(
                &vfs,
                config.block_rows,
                &|ts| validator.state_at(ts),
                &|t, id, after, upto| validator.mutated_in(t, id, after, upto),
            )
            .unwrap()
            .len();
            assert_eq!(now.derived_mismatches, 0, "code review of item 5b, L2");
        }
    });
    eprintln!("bytes by kind: {totals:?}");
    assert!(
        totals.get("seg").is_some_and(|n| *n > 0) && totals.get("idx").is_some_and(|n| *n > 0),
        "{totals:?}"
    );
    assert!(
        checked > 30,
        "{checked} files checked against the shadow state"
    );
}

/// `Engine::representation_bytes`: zero without representations, the segment, delta and
/// index parts once both are attached, the delta growing with commits.
#[test]
fn representation_bytes_report_the_attached_representations() {
    let e = Engine::create(
        Arc::new(SimVfs::new(1)),
        EngineConfig {
            row_storage: RowStorage::Reference,
            ..EngineConfig::default()
        },
    )
    .unwrap();
    let (t, _) = e.create_table(table()).unwrap();
    let mut rng = ChaCha8Rng::seed_from_u64(1);
    for _ in 0..300 {
        random_commit(&e, t, &mut rng);
    }
    assert_eq!(e.representation_bytes().total(), 0);
    e.create_projection(
        "p",
        t,
        vec![ColumnId::ZERO, ColumnId::new(1), ColumnId::new(2)],
    )
    .unwrap();
    e.create_index("i", t, ColumnId::new(1)).unwrap();
    assert!(e.wait_for_coverage(ProjectionId::ZERO, e.visible_ts(), WAIT));
    assert!(e.wait_for_index(IndexId::ZERO, e.visible_ts(), WAIT));
    let built = e.representation_bytes();
    assert!(
        built.segments > 0 && built.indexes > 0,
        "both parts reported: {built:?}"
    );
    for _ in 0..300 {
        random_commit(&e, t, &mut rng);
    }
    let after = e.representation_bytes();
    assert!(after.deltas > built.deltas, "{built:?} → {after:?}");
}

/// Code review of item 5b, L1: a checkpoint attempt that panics in the middle of its writes
/// (here the test hook, before the last representation write: the system, table and segment
/// files are on disk) retires the files it created, so the next checkpoint's cleanup deletes
/// them instead of leaving them as orphans until a recovery's scan; the writer buffer of a
/// segment file is reported (`CheckpointStats::max_buffered`, L6).
#[test]
fn a_panicking_checkpoint_retires_the_files_it_created() {
    let run = |panic_at: Option<u64>| {
        let vfs = SimVfs::new(9);
        let config = EngineConfig {
            row_storage: RowStorage::Reference,
            ..EngineConfig::default()
        };
        let e = Engine::create(Arc::new(vfs.clone()), config).unwrap();
        let (t, _) = e.create_table(table()).unwrap();
        let mut rng = ChaCha8Rng::seed_from_u64(9);
        for _ in 0..50 {
            random_commit(&e, t, &mut rng);
        }
        e.create_projection("p", t, vec![ColumnId::ZERO, ColumnId::new(2)])
            .unwrap();
        e.create_index("i", t, ColumnId::new(1)).unwrap();
        assert!(e.wait_for_coverage(ProjectionId::ZERO, e.visible_ts(), WAIT));
        assert!(e.wait_for_index(IndexId::ZERO, e.visible_ts(), WAIT));
        let calls = Arc::new(AtomicU64::new(0));
        let counter = calls.clone();
        e.set_checkpoint_hook(Some(Arc::new(move |_: &EngineInner| {
            let n = counter.fetch_add(1, Ordering::Relaxed) + 1;
            assert!(Some(n) != panic_at, "injected checkpoint panic");
        })));
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| e.checkpoint()));
        e.set_checkpoint_hook(None);
        (vfs, e, t, calls.load(Ordering::Relaxed), result.is_err())
    };
    let (_, e, _, calls, panicked) = run(None);
    assert!(!panicked && calls >= 3);
    assert!(
        e.checkpoint_stats().max_buffered >= 1 << 20,
        "the segment writer's 1 MiB buffer is reported: {:?}",
        e.checkpoint_stats()
    );
    let (vfs, e, t, _, panicked) = run(Some(calls)); // before the index write
    assert!(panicked);
    let orphans = |vfs: &SimVfs, e: &EngineInner| -> Vec<String> {
        let referenced: BTreeSet<String> = e
            .current_manifest()
            .files()
            .map(|(k, f)| file_name(f.id, k))
            .collect();
        vfs.list()
            .unwrap()
            .into_iter()
            .filter(|n| nexdb_log::files::parse_file_name(n).is_some() && !referenced.contains(n))
            .collect()
    };
    assert!(
        orphans(&vfs, &e).iter().any(|n| n.ends_with(".seg")),
        "the attempt wrote a segment file: {:?}",
        orphans(&vfs, &e)
    );
    let mut rng = ChaCha8Rng::seed_from_u64(10);
    random_commit(&e, t, &mut rng);
    e.checkpoint().unwrap();
    assert_eq!(
        orphans(&vfs, &e),
        Vec::<String>::new(),
        "retired and deleted"
    );
}
