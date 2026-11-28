// Fixture of `scripts/check-disallowed.sh` (Phase 29c, ADR 0041 decision 7): `nexdb-query` and
// `nexdb-bench` do not call the `#[doc(hidden)]` methods of the foundation types that
// `nexdb-txn` re-exports. The script expects exactly the lines that end with a VIOLATION
// comment to be reported. This file is never compiled.

fn f(sub: &Subscription, stats: &LockStats, record: Record) {
    sub.cancel(); // VIOLATION: a distinctive method name, on any receiver
    let _ = sub.queued_mutations(); // VIOLATION: likewise
    let _ = x.with_locks(4, locks); // VIOLATION: likewise
    let _ = Published::without_patches(record); // VIOLATION: an associated function
    let _ = stats.lock_ranked(&m, class, 3); // VIOLATION: a lock function
    let _ = stats.lock_std(&m, class); // VIOLATION: likewise
    let _ = Subscription::new(4); // VIOLATION: the loom constructor
    let _ = nexdb_txn::Subscription::push(&sub, r); // VIOLATION: a qualified call of a generic name
    let _ = LockStats::read(stats, &l, class); // VIOLATION: likewise
    let _ = <LockStats>::lock(stats, &m, class); // VIOLATION: likewise
    let _ = f(Subscription :: with_locks); // VIOLATION: spaces around the path separator
    let _ = LockStats::new(true); // a public constructor, not hidden
    let _ = sub.take(8); // a public method
    v.push(1); // a generic name on a value: not seen by this rule (its limit)
    let _ = handle.cancelled(); // a longer name: not a call of `cancel`
    // sub.cancel() in a comment is not code.
    /// A doc comment naming Subscription::new is not code.
    let _ = "stats.lock_std(&m)"; // a string literal: not a call
}
