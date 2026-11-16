//! Loom models of the projection's publication protocols (Phase 11 spec, "Loom models"; item
//! 6), driving the real [`ProjectionWriter`], delta log and generation builds through the
//! `crate::sync` and `nexdb_column` shims with tiny chunks. The commit section is modelled by
//! a loom mutex around the writer.

#![allow(clippy::unwrap_used)]

use nexdb_column::{DeltaWriter, GenerationBuild, Overlay, Segment, SwapKind};
use nexdb_core::{
    CatalogVersion, ColumnDef, ColumnId, DataType, ProjectionDef, ProjectionId, Row, RowId,
    TableDef, TableId, Timestamp, TxnId, Value,
};
use nexdb_log::{CommitRecord, MutationOp, Record, RowMutation};

use super::{ProjectionRoot, ProjectionShared, ProjectionWriter};
use crate::locks::LockStats;
use crate::root::Root;
use crate::sync::{Arc, Mutex, lock};
use crate::synchronous::{Retired, SyncWriter};

const T: TableId = TableId::ZERO;

/// A projection of one `Int64` column over an empty segment at `T0 = 0`, and its writer
/// (chunks of `chunk` entries, tail sealed at `tail`), not yet attached.
pub(crate) fn fixture(
    chunk: usize,
    tail: usize,
) -> (std::sync::Arc<ProjectionShared>, ProjectionWriter) {
    let table = TableDef {
        id: T,
        name: "t".to_owned(),
        columns: vec![ColumnDef {
            name: "v".to_owned(),
            data_type: DataType::Int64,
            nullable: false,
        }],
        primary_key: vec![ColumnId::ZERO],
        storage: Default::default(),
        evolution: Default::default(),
    };
    let def = ProjectionDef {
        id: ProjectionId::ZERO,
        name: "p".to_owned(),
        table: T,
        columns: vec![ColumnId::ZERO],
    };
    let shared = std::sync::Arc::new(ProjectionShared::new(def, &table));
    let segment = std::sync::Arc::new(Segment::build(
        Timestamp::ZERO,
        &[DataType::Int64],
        4,
        Vec::new(),
    ));
    let delta = DeltaWriter::new(segment, shared.next_generation(), chunk, tail);
    let writer = ProjectionWriter {
        shared: shared.clone(),
        delta,
        lower: Timestamp::ZERO,
        from_compaction: false,
        follower: None,
        dropped: None,
        stats: std::sync::Arc::default(),
    };
    (shared, writer)
}

/// Commit `ts` putting `(row sequence, value)` pairs.
pub(crate) fn record(ts: u64, puts: &[(u64, i64)]) -> Record {
    Record::Commit(CommitRecord {
        commit_ts: Timestamp::new(ts),
        txn_id: TxnId::new(ts),
        catalog_version: CatalogVersion::new(1),
        mutations: puts
            .iter()
            .map(|(seq, v)| RowMutation {
                table: T,
                row_id: RowId::new(*seq),
                op: MutationOp::Put(Row::new(vec![Value::Int64(*v)])),
            })
            .collect(),
    })
}

/// The rows `(sequence, value)` a root answers at `ts`.
pub(crate) fn rows(root: &ProjectionRoot, ts: u64) -> Vec<(u64, i64)> {
    root.delta
        .merge_scan(Timestamp::new(ts), &[0], None, &Overlay::new())
        .0
        .rows()
        .into_iter()
        .map(|(id, v)| match v[0] {
            Value::Int64(x) => (id.sequence, x),
            _ => unreachable!(),
        })
        .collect()
}

/// Attaches `writer` at `applied` (as the handover's attach does).
pub(crate) fn attach(writer: &mut ProjectionWriter, applied: u64) {
    let mut retired = Retired::default();
    writer.attach(&LockStats::default(), &mut retired, Timestamp::new(applied));
}

/// The published root, which must be `Live`.
fn live(shared: &ProjectionShared) -> Arc<Root<ProjectionRoot>> {
    let root = shared.rep.root.load(&LockStats::default());
    assert!(matches!(&*root, Root::Live(_)));
    root
}

fn state(root: &Root<ProjectionRoot>) -> &ProjectionRoot {
    match root {
        Root::Live(r) => r,
        Root::Empty => unreachable!(),
    }
}

/// Writer ∥ reader: a two-entry commit crossing a chunk boundary (chunks of 2, sealed at 2)
/// is seen whole or not at all, and no unset slot is ever read. Checked by hand: fails when
/// the root is published between the commit's two appends.
#[test]
fn loom_delta_append_is_published_whole() {
    loom::model(|| {
        let (shared, mut writer) = fixture(2, 2);
        writer.apply_private(&record(1, &[(0, 1)]), &[None]);
        attach(&mut writer, 1);
        let w = loom::thread::spawn(move || {
            let mut retired = Retired::default();
            writer.apply(
                &record(2, &[(1, 2), (2, 2)]),
                &[None, None],
                &LockStats::default(),
                &mut retired,
            );
            writer.advance(Timestamp::new(2));
            drop(retired);
        });
        let root = live(&shared);
        let seen = rows(state(&root), 2);
        assert!(
            seen == vec![(0, 1)] || seen == vec![(0, 1), (1, 2), (2, 2)],
            "partial commit: {seen:?}"
        );
        drop(root);
        w.join().unwrap();
        assert_eq!(rows(state(&live(&shared)), 2).len(), 3);
    });
}

/// Writer (two commits under the modelled commit mutex) ∥ swapper (a rewrite at `H = 1`:
/// build outside, catch up, register the follower and install, each under the mutex) ∥
/// reader at the pinned `T = 1`: the reader's answer is the same before and after the swap,
/// and the final generation holds every append exactly once. Checked by hand: fails when the
/// registration skips the copy of the remaining entries, or when `apply` does not append to
/// the follower.
#[test]
fn loom_generation_swap_loses_no_append() {
    let mut builder = loom::model::Builder::new();
    builder.preemption_bound = Some(3);
    builder.check(|| {
        let (shared, mut writer) = fixture(2, 2);
        writer.apply_private(&record(1, &[(0, 1)]), &[None]);
        attach(&mut writer, 1);
        let section = Arc::new(Mutex::new(writer));
        let s = section.clone();
        let committer = loom::thread::spawn(move || {
            for (ts, puts) in [(2, [(1, 2)]), (3, [(0, 3)])] {
                let mut w = lock(&s);
                let mut retired = Retired::default();
                w.apply(
                    &record(ts, &puts),
                    &[None],
                    &LockStats::default(),
                    &mut retired,
                );
                w.advance(Timestamp::new(ts));
            }
        });
        let (sh, s) = (shared.clone(), section.clone());
        let swapper = loom::thread::spawn(move || {
            let root0 = live(&sh);
            let mut build = GenerationBuild::start(
                &state(&root0).delta,
                Timestamp::new(1),
                SwapKind::Rewrite,
                sh.next_generation(),
                2,
            );
            drop(root0);
            build.catch_up(&state(&live(&sh)).delta).unwrap();
            {
                let mut w = lock(&s);
                let follower = build.into_follower(&w.delta).unwrap();
                w.follower = Some(super::Follower {
                    delta: follower,
                    lower: Timestamp::new(1),
                    from_compaction: None,
                });
            }
            let mut w = lock(&s);
            let f = w.follower.take().unwrap();
            let old = std::mem::replace(&mut w.delta, f.delta);
            w.lower = f.lower;
            let mut retired = Retired::default();
            w.publish(&LockStats::default(), &mut retired);
            drop(old);
        });
        let root = live(&shared);
        assert_eq!(rows(state(&root), 1), vec![(0, 1)], "the pinned answer");
        drop(root);
        committer.join().unwrap();
        swapper.join().unwrap();
        let root = live(&shared);
        assert_eq!(
            rows(state(&root), 1),
            vec![(0, 1)],
            "the pinned answer after the swap"
        );
        assert_eq!(rows(state(&root), 3), vec![(0, 3), (1, 2)]);
        assert_eq!(
            state(&root).delta.version_count(),
            3,
            "every append exactly once"
        );
        assert_eq!(state(&root).lower, Timestamp::new(1));
    });
}

/// A rewrite at `h` of the published generation, built outside the modelled commit mutex.
pub(crate) fn rewrite_build(shared: &ProjectionShared, h: Timestamp) -> GenerationBuild {
    let root = live(shared);
    GenerationBuild::start(
        &state(&root).delta,
        h,
        SwapKind::Rewrite,
        shared.next_generation(),
        2,
    )
}

/// Under the modelled commit mutex: registers `build` (copying the rest) and installs it at
/// once with the lower bound raised to `h`, publishing the new root.
pub(crate) fn register_and_install(w: &mut ProjectionWriter, build: GenerationBuild, h: Timestamp) {
    let follower = build.into_follower(&w.delta).unwrap();
    let old = std::mem::replace(&mut w.delta, follower);
    w.lower = w.lower.max(h);
    let mut retired = Retired::default();
    w.publish(&LockStats::default(), &mut retired);
    drop(old);
}
