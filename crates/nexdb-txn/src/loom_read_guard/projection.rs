//! The read-guard model for projections (Phase 11 spec, "Loom models"; item 6): a reader
//! under the read guard loads the projection's root at its pin and scans it, against GC
//! (exclude the pin, compute the horizon, rewrite the delta at it and install the new
//! generation with the raised lower bound under the modelled commit mutex). The reader returns
//! the snapshot's exact rows or `SnapshotTooOld`, never `NotCovered` while live and never
//! pruned data.

use nexdb_core::Timestamp;

use super::{Guarded, exact_or_too_old};
use crate::locks::LockStats;
use crate::projection::loom_tests::{
    attach, fixture, record, register_and_install, rewrite_build, rows,
};
use crate::root::Root;
use crate::sync::{Arc, Mutex, lock};
use crate::synchronous::SyncWriter;

/// Row 0 = 1, 2, 3 at commits 1, 2, 3; a reader pinned at 2 against a rewrite at the horizon
/// 3 (after the pin's exclusion). Checked by hand: fails when the install publishes the new
/// generation before GC excludes the pin (the reader then sees `NotCovered` while live).
#[test]
fn loom_excluded_reader_never_sees_a_rewritten_projection() {
    let mut builder = loom::model::Builder::new();
    builder.preemption_bound = Some(3);
    builder.check(|| {
        let (shared, mut writer) = fixture(2, 2);
        for t in 1..=3 {
            writer.apply_private(&record(t, &[(0, i64::try_from(t).unwrap())]), &[None]);
        }
        attach(&mut writer, 3);
        let section = Arc::new(Mutex::new(writer));
        let guarded = Guarded::new(2, 3);
        let (g, s, sh) = (guarded.clone(), section.clone(), shared.clone());
        let gc = loom::thread::spawn(move || {
            let h = g.exclude_and_horizon();
            let build = rewrite_build(&sh, h);
            register_and_install(&mut lock(&s), build, h);
        });
        let at = guarded.at();
        let outcome = guarded.read(|| {
            shared
                .rep
                .covered(&LockStats::default(), at)
                .map(|root| rows(&root, at.get()))
        });
        exact_or_too_old(outcome, |r| {
            assert_eq!(r.expect("covered while live"), vec![(0, 2)], "row 0 at 2");
        });
        gc.join().unwrap();
        let root = shared.rep.root.load(&LockStats::default());
        assert!(matches!(&*root, Root::Live(r) if r.lower == Timestamp::new(3)));
    });
}
