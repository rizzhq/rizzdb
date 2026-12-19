// Fixture of `cargo xtask check-disallowed` (Phase 29c, ADR-0041 decision 7; review of items
// 4-5, finding 1): `rizzdb-query` and `rizzdb-bench` name none of the foundation types that
// `rizzdb-txn` re-exports with `#[doc(hidden)]` methods (`Subscription`, `Published`,
// `LockStats`, `WaitHistogram`, `Timed`), nor `subscribe_at_current`, and call none of the
// distinctive hidden methods on any receiver. Comments and string and char literals are not
// code. The script expects exactly the lines that end with a VIOLATION comment to be reported.
// This file is never compiled.

use rizzdb_txn::Subscription as S; // VIOLATION: an alias names the type
type P = rizzdb_txn::Published; // VIOLATION: a type alias names the type

fn f(sub: &S, stats: &rizzdb_txn::locks::LockStats, record: Record) { // VIOLATION: a parameter type
    sub.push(r); // a generic name on a value: reachable only through a named type (above)
    let (_, _, s) = engine.subscribe_at_current().unwrap(); // VIOLATION: the one source of a subscription
    sub.cancel(); // VIOLATION: a distinctive method name, on any receiver
    let _ = sub.queued_mutations(); // VIOLATION: likewise
    let _ = x.with_locks(4, locks); // VIOLATION: likewise
    let _ = P::without_patches(record); // VIOLATION: an associated function through an alias
    let _ = stats.lock_ranked(&m, class, 3); // VIOLATION: a lock function
    let _ = stats.lock_std(&m, class); // VIOLATION: likewise
    s.commit_waits.record_wait(d); // VIOLATION: the histogram's hidden recorder
    let r = scan.as_request(); // VIOLATION: `BitmapScan`'s hidden conversion (review of item 7, F1)
    let _ = sub
        .r#cancel(); // VIOLATION: a raw identifier, on a continued line
    let _ = sub. /* a block comment between */ cancel(); // VIOLATION: a comment in the path
    m!(sub.with_locks(1)); // VIOLATION: inside a macro's input
    let _ = '"'; sub.cancel(); // VIOLATION: after a char literal holding a quote
    let _ = Subscription // VIOLATION: a path split over lines
        ::new(4);
    let _ = handle.cancelled(); // a longer name: not a call of `cancel`
    let cancel = true; // a binding named like a method: not a call
    let _ = samples.record(op, d); // another type's `record`
    // sub.cancel() in a comment is not code.
    /* Subscription::new in a block comment
       spanning lines, /* nested */ is not code: LockStats */
    /// A doc comment naming Subscription::new is not code.
    let _ = "stats.lock_std(&m) Published"; // a string literal: not code
    let _ = r#"a raw "string" naming WaitHistogram"#; // likewise
    let _ = "a string
        spanning lines: Subscription::new"; // likewise
    let _ = b'\''; let _ = 'a; // a byte literal and a lifetime-like label are not strings
    let _ = LockStatsSnapshot::default(); // a longer type name: not `LockStats`
    let _ = ctx.cancel; // a field read on ExecCtx/CancelToken: not a call
    let _ = self.cancel; // a field read: not a call
    CancelToken::cancel(&cancel_token); // query-layer cancellation helper: allowed
    ExecCtx::cancel(&exec_ctx); // query-layer cancellation helper: allowed
    cancel_token.cancel(); // query-layer cancellation receiver: allowed
    exec_ctx.cancel(); // query-layer cancellation receiver: allowed
    budget_guard.cancel(); // query-layer cancellation receiver: allowed
    S::cancel(sub); // VIOLATION: associated cancel call on a non-query receiver
}
