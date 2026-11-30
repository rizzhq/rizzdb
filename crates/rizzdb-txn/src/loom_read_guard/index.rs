//! The read-guard model for indexes (Phase 11 item 7): a reader under the read guard loads an
//! index root against GC (exclude the pin, compute the horizon, prune the authority, then a
//! per-row prune install that raises the lower bound and removes the bit the excluded reader
//! needs). The install reaches the reader only through the root cell's mutex, which orders the
//! exclusion before the reader's leave check: the reader returns its snapshot's bit or
//! `SnapshotTooOld`, never a pruned root as covered.

use rizzdb_core::{Timestamp, Value};

use super::{Guarded, exact_or_too_old};
use crate::index::loom_tests::{T, setup};

/// Row 0 = "a" at 2, "b" at 3 (dirty: bits a and b); the reader's pin at 2 (`visible_ts` 3).
#[test]
fn loom_excluded_index_reader_never_sees_a_pruned_root() {
    let mut builder = loom::model::Builder::new();
    builder.preemption_bound = Some(3);
    builder.check(|| {
        let model = setup(&[(3, "b")]);
        let guarded = Guarded::new(2, 3);
        let (m, g) = (model.clone(), guarded.clone());
        let gc = loom::thread::spawn(move || {
            let h = g.exclude_and_horizon();
            while m.store.table(T).gc.prune(h, 1).more {}
            m.prune(h); // removes the bit of "a"
        });
        let at = guarded.at();
        let outcome = guarded.read(|| {
            model.shared.rep.covered(&model.locks, at).map(|root| {
                root.position(0)
                    .bitmaps
                    .get(&Value::text("a"))
                    .is_some_and(|b| b.contains(0))
            })
        });
        exact_or_too_old(outcome, |bit| {
            assert!(
                bit.expect("covered while live"),
                "row 0 = a at 2 has its bit"
            );
        });
        gc.join().unwrap();
        assert_eq!(at, Timestamp::new(2));
    });
}
