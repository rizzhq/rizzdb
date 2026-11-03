//! The read-guard loom models (Phase 10 spec, "Liveness of a snapshot"; Phase 11 spec, "Loom
//! models"): a reader under the read guard (enter, read, leave) against GC (exclude the pin,
//! compute the horizon, prune). The reader returns the snapshot's data or `SnapshotTooOld`,
//! never pruned data. [`Guarded`] is the shared harness; Phase 11 items 6 and 7 add one file
//! per representation (`projection.rs`, `index.rs`) beside the Phase 10 model below.

#![allow(clippy::unwrap_used)]

mod index;
mod projection;

use nexdb_core::{Error, Result, Timestamp};

use crate::clock::{MonoTime, SimClock};
use crate::registry::{PinKind, SnapshotPin, SnapshotRegistry};
use crate::sync::{Arc, AtomicU64, Ordering};

/// A read-only pin and the registry and `visible_ts` it lives in.
#[derive(Clone)]
pub(crate) struct Guarded {
    registry: Arc<SnapshotRegistry>,
    visible: Arc<AtomicU64>,
    pin: Arc<SnapshotPin>,
}

impl Guarded {
    /// A read-only pin at `pinned`; then `visible_ts` moves to `visible`.
    pub fn new(pinned: u64, visible: u64) -> Self {
        let clock = SimClock::new();
        let visible_ts = Arc::new(AtomicU64::new(pinned));
        let registry = SnapshotRegistry::new();
        let pin = Arc::new(SnapshotRegistry::pin_current(
            &registry,
            &visible_ts,
            PinKind::ReadOnly,
            &*clock,
        ));
        visible_ts.store(visible, Ordering::Release);
        Self {
            registry,
            visible: visible_ts,
            pin,
        }
    }

    /// The pinned snapshot.
    pub fn at(&self) -> Timestamp {
        self.pin.ts()
    }

    /// GC's first steps: exclude the pin, then compute the version horizon (above the pin).
    pub fn exclude_and_horizon(&self) -> Timestamp {
        self.registry.exclude(&self.pin, &self.visible);
        self.registry
            .horizons(&self.visible, MonoTime(0), std::time::Duration::MAX)
            .version
    }

    /// The read guard around `read`: enter (liveness), read, leave (liveness again, which
    /// discards whatever `read` returned if the pin was excluded meanwhile).
    pub fn read<R>(&self, read: impl FnOnce() -> R) -> Result<R> {
        self.pin.check_live()?; // enter
        let r = read();
        self.pin.check_live()?; // leave
        Ok(r)
    }

    /// **Must-fail checks only:** [`Guarded::read`] without its leave check.
    pub fn read_without_leave<R>(&self, read: impl FnOnce() -> R) -> Result<R> {
        self.pin.check_live()?; // enter
        Ok(read())
    }
}

/// Asserts the reader's outcome: checked by `exact` if it read, else `SnapshotTooOld`.
pub(crate) fn exact_or_too_old<R>(outcome: Result<R>, exact: impl FnOnce(R)) {
    match outcome {
        Ok(r) => exact(r),
        Err(e) => assert!(matches!(e, Error::SnapshotTooOld { .. }), "{e:?}"),
    }
}

/// The Phase 10 model over the Phase 10 projection delta: a reader (delta merge at 2 under the
/// projection lock, refused below the pruned bound) against GC (delta coverage raise and
/// one-entry prune steps). Its index half moved to `index.rs` with Phase 11 item 7.
#[test]
fn loom_excluded_reader_never_sees_pruned_representations() {
    use nexdb_column::oracle::DeltaStore;
    use nexdb_column::{Overlay, Segment};
    use nexdb_core::{DataType, PartitionId, RowId, Value};

    use crate::sync::{RwLock, read, write};

    let mut builder = loom::model::Builder::new();
    builder.preemption_bound = Some(3);
    builder.check(|| {
        // A projection delta of row 0: values 2 at 2, 3 at 3, over an empty segment.
        let segment = Segment::build(Timestamp::new(1), &[DataType::Int64], 4, Vec::new());
        let mut delta = DeltaStore::for_segment(&segment);
        for t in [2, 3] {
            delta.apply(
                RowId::new(PartitionId::ZERO, 0),
                Timestamp::new(t),
                Some(&[Value::Int64(i64::try_from(t).unwrap())]),
            );
        }
        let projection = Arc::new(RwLock::new((delta, Timestamp::ZERO)));
        let guarded = Guarded::new(2, 3);
        let (pr, g) = (projection.clone(), guarded.clone());
        let gc = loom::thread::spawn(move || {
            let h = g.exclude_and_horizon();
            {
                let mut w = write(&pr);
                w.1 = w.1.max(h);
            }
            while write(&pr).0.prune_step(h, 1).more {}
        });
        let at = guarded.at();
        let outcome = guarded.read(|| {
            let p = read(&projection);
            (p.1 <= at).then(|| {
                p.0.merge_scan(&segment, at, &[0], None, &Overlay::new())
                    .0
                    .rows()
            })
        });
        exact_or_too_old(outcome, |rows| {
            assert_eq!(
                rows.expect("covered while live"),
                vec![(RowId::new(PartitionId::ZERO, 0), vec![Value::Int64(2)])],
                "the delta at 2"
            );
        });
        gc.join().unwrap();
    });
}
