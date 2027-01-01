use super::*;
use crate::clock::{Clock, MonoTime, SimClock};
use crate::conflict::ConflictTable;
use crate::reference::RefAuthority;
use crate::registry::SnapshotRegistry;
use crate::table::Gc;
use rizzdb_core::{ColumnDef, ConflictTarget, DataType, TableDef};
use rizzdb_log::{MutationOp, RowMutation};
use rizzdb_sync::sync::{AtomicU64, Mutex};
use std::time::Duration;

const T: TableId = TableId::ZERO;
const LIMIT: Duration = Duration::from_secs(1);

fn model(f: impl Fn() + Sync + Send + 'static) {
    let mut builder = loom::model::Builder::new();
    builder.preemption_bound = Some(3);
    builder.check(f);
}

fn id(i: u64) -> RowId {
    RowId::new(i)
}

fn put(i: u64, v: i64) -> RowMutation {
    RowMutation {
        table: T,
        row_id: id(i),
        op: MutationOp::Put(Row::new(vec![
            Value::Int64(i64::try_from(i).unwrap()),
            Value::Int64(v),
        ])),
    }
}

/// Rows 0 and 1 inserted at 2 (`v = 0`) and updated at 3 (`v = 3`): two versions each.
fn two_version_rows() -> std::sync::Arc<RefAuthority> {
    let col = |name: &str| ColumnDef {
        name: name.to_owned(),
        data_type: DataType::Int64,
        nullable: false,
    };
    let def = TableDef {
        id: T,
        name: rizzdb_core::ObjectName::in_public("t"),
        columns: vec![col("k"), col("v")],
        primary_key: vec![ColumnId::ZERO],
        primary_key_index: Some(rizzdb_core::IndexId::ZERO),
        storage: Default::default(),
        evolution: Default::default(),
        constraints: Default::default(),
    };
    let a = RefAuthority::new(def, Timestamp::new(1), 2, std::sync::Arc::default());
    a.apply_rows(Timestamp::new(2), &[&put(0, 0), &put(1, 0)]);
    a.apply_rows(Timestamp::new(3), &[&put(0, 3), &put(1, 3)]);
    std::sync::Arc::new(a)
}

/// A reader (enter, chunked authority read of two-version rows at 2, leave) against GC
/// (exclude the pin, compute the horizon, prune): the reader returns the exact snapshot or
/// `SnapshotTooOld`, never pruned data. Fails if
/// the leave check is removed (checked by hand).
#[test]
fn loom_excluded_reader_never_returns_pruned_data() {
    model(|| {
        let clock = SimClock::new();
        let authority = two_version_rows();
        let visible = Arc::new(AtomicU64::new(2));
        let r = SnapshotRegistry::new();
        let pin = Arc::new(SnapshotRegistry::pin_current(
            &r,
            &visible,
            PinKind::ReadOnly,
            &*clock,
        ));
        visible.store(3, Ordering::Release);
        let (a, v, r2, p) = (authority.clone(), visible.clone(), r.clone(), pin.clone());
        let gc = loom::thread::spawn(move || {
            r2.exclude(&p, &v);
            let h = r2.horizons(&v, MonoTime(0), Duration::MAX);
            // Incremental GC: one change-list entry per step.
            while a.prune(h.version, 1).more {}
        });
        let read = || -> Result<Vec<(RowId, Row)>> {
            pin.check_live()?; // enter
            let rows = crate::table::read_all(&*authority, Timestamp::new(2), 1)?;
            pin.check_live()?; // leave
            Ok(rows)
        };
        match read() {
            Ok(rows) => {
                let expected: Vec<(RowId, Row)> = (0..2)
                    .map(|i| {
                        (
                            id(i),
                            Row::new(vec![
                                Value::Int64(i64::try_from(i).unwrap()),
                                Value::Int64(0),
                            ]),
                        )
                    })
                    .collect();
                assert_eq!(rows, expected, "a live read is the snapshot at 2");
            }
            Err(e) => assert!(matches!(e, Error::SnapshotTooOld { .. }), "{e:?}"),
        }
        gc.join().unwrap();
    });
}

/// Commit (lock, load the horizon, prune, liveness, validate) against GC (exclude the
/// expired pin, publish the conflict horizon) with a conflicting entry above `read_ts`: the
/// commit fails with `SnapshotTooOld` or `WriteConflict`, never succeeds. The table lives
/// behind the commit mutex only, and its prune asserts it runs inside the commit section.
/// Fails with liveness checked before the prune (checked by hand).
#[test]
fn loom_expired_commit_never_validates_against_a_pruned_table() {
    model(|| {
        let clock = SimClock::new();
        let visible = Arc::new(AtomicU64::new(1));
        let r = SnapshotRegistry::new();
        let pin = SnapshotRegistry::pin_current(&r, &visible, PinKind::ReadWrite, &*clock);
        // A commit at 2 changed row 0 after the transaction's read_ts 1.
        let mut table = ConflictTable::default();
        let ct = crate::catalog::CommittedTableId::ZERO;
        table.record(
            Timestamp::new(2),
            [(ct, id(0))],
            [(ct, rizzdb_core::IndexId::ZERO, Key::from_bytes(&[0]))],
        );
        visible.store(2, Ordering::Release);
        let section = Arc::new(Mutex::new(table));
        let conflict_horizon = Arc::new(AtomicU64::new(1));
        clock.advance(LIMIT * 2); // the pin expired; GC finds it first
        let (r2, v2, h2, c2) = (
            r.clone(),
            visible.clone(),
            conflict_horizon.clone(),
            clock.clone(),
        );
        let gc = loom::thread::spawn(move || {
            let h = r2.horizons(&v2, c2.now(), LIMIT);
            h2.fetch_max(h.conflict.get(), Ordering::Release);
        });
        let outcome = {
            let mut table = section.lock().unwrap();
            let _flag = rizzdb_sync::locks::enter_commit_section();
            prune_then_check_liveness(&mut table, &conflict_horizon, 1_024, || pin.check_live())
                .and_then(|()| {
                    if table.row_changed_after(ct, id(0), Timestamp::new(1)) {
                        Err(Error::WriteConflict {
                            table: T,
                            target: ConflictTarget::Row(id(0)),
                        })
                    } else {
                        Ok(())
                    }
                })
        };
        assert!(
            matches!(
                outcome,
                Err(Error::SnapshotTooOld { .. } | Error::WriteConflict { .. })
            ),
            "an expired commit validated against a pruned table: {outcome:?}"
        );
        gc.join().unwrap();
    });
}
