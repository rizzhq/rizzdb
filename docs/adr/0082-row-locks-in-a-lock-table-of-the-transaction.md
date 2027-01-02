# ADR-0082 — Row locks in a lock table of the transaction layer

- **Status:** accepted
- **Created:** 2026-12-15
- **Amended by:** [ADR-0137](0137-four-mode-postgresql-row-lock-matrix.md)
- **Related:** [ADR-0005](0005-snapshot-isolation-first-committer-wins.md), [ADR-0019](0019-lock-hold-invariant.md), [ADR-0058](0058-layered-sql-dialect-postgresql-compatibility.md), [ADR-0080](0080-explicit-query-context-one-memory-reservation.md), [ADR-0081](0081-large-transactions-are-wal-chunks-with-a-commit.md)

## Context

The engine runs snapshot isolation with first-committer-wins ([ADR-0005](0005-snapshot-isolation-first-committer-wins.md)). Two transactions that
write the same row never wait: the later committer fails with 40001. There is no lock table,
and `SELECT ... FOR UPDATE` is a syntax error. Applications that serialize work on a row
(queues, counters, account balances) need to wait for it, not retry.

## Decision

**Surface.** `SELECT ... FOR UPDATE | FOR NO KEY UPDATE | FOR SHARE | FOR KEY SHARE`
`[OF table, ...] [NOWAIT | SKIP LOCKED]`, and the `lock_timeout` setting. The four strengths
map to two modes: `Exclusive` (the two `UPDATE` forms) and `Shared`.

**Lock table.** `rizzdb-txn` holds a sharded in-memory table keyed by `(TableId, RowId)`. An
entry has its holders, their mode, and a FIFO queue of waiters. Locks are not logged and do not
survive a restart; no transaction survives one either. A lock is held to the end of its
transaction and released after publish or rollback. Rolling back to a savepoint keeps locks.

**Who locks.**

- A locking `SELECT` locks every row it returns, after the row passed the filter.
- `UPDATE` and `DELETE` take `Exclusive` on each row before writing it, so two writers of one
  row wait instead of both running to commit.
- `INSERT` takes no row lock; unique-key conflicts stay with first-committer-wins.
- A foreign-key check does not lock the parent row; it stays a validated read ([ADR-0005](0005-snapshot-isolation-first-committer-wins.md)).

**After a wait.** First-committer-wins stays the authority for correctness; locks only order
the work. When a lock is granted and the row has a committed version newer than the waiter's
snapshot:

- if no earlier statement of the transaction has used the snapshot, the transaction takes a new
  snapshot and the statement runs again (bounded retries, then 40001);
- otherwise the statement fails with 40001, as it would at commit.

A single-statement transaction and the first statement of an explicit one therefore wait and
succeed. This is more permissive than PostgreSQL's REPEATABLE READ and stricter than its READ
COMMITTED; the compatibility document states it.

**Waiting.** A waiter blocks on the entry, never while holding a ranked engine lock or the
commit lock. It wakes on grant, on cancellation or statement timeout of its query context
([ADR-0080](0080-explicit-query-context-one-memory-reservation.md)), or when `lock_timeout` passes on the `Clock` seam; the timeout and `NOWAIT` return
55P03. `SKIP LOCKED` skips a row that is locked or has a version newer than the snapshot.

**Deadlocks.** A wait-for graph is checked when a transaction starts to wait. If the new edge
closes a cycle, the requester fails with 40P01. No timer-based detection.

**Bounds.** Row locks of one transaction are charged to its memory account. Above
`max_row_locks_per_transaction` the transaction's locks on a table escalate to one table-level
entry of the same mode. A locking `SELECT` in a read-only transaction fails with 25006.

**Scope.** Not included: advisory locks, `LOCK TABLE`, predicate or gap locks, serializable
isolation.

## Alternatives considered

- **Locks as row versions or intents in the LSM tree:** they survive restarts and replicate,
  which a single node does not need, and every lock becomes a logged write.
- **Wait inside the conflict table at commit:** the transaction has already done its work
  against a stale snapshot; waiting there cannot avoid the retry.
- **`FOR UPDATE` as a validated read without waiting:** gives the right result but still fails
  under contention, which is the problem to solve.
- **READ COMMITTED semantics after a wait (re-evaluate the row in place):** a second isolation
  level with its own anomalies; the statement-level retry gives the common case without it.
- **Timeout-only deadlock handling:** a deadlock would cost the full timeout and report 55P03.

## Consequences

- Contention on a hot row waits in order; 40001 remains for multi-statement transactions that
  read before they lock.
- Every `UPDATE` and `DELETE` pays one lock-table operation per row, which must be measured on
  `oltp-embedded` against the 10% rule.
- The lock table is one more concurrent structure: model tests under the deterministic executor,
  Hermitage and `pg_isolation` cases for waits, deadlocks, `NOWAIT` and `SKIP LOCKED`.
- Chunked transactions ([ADR-0081](0081-large-transactions-are-wal-chunks-with-a-commit.md)) reach the escalation bound quickly; their locks are
  table-level in practice.

*Current specification:* [MVCC & Transactions](../internals/mvcc-and-transactions.md).

## Amendments

### 2027-01-02 — [ADR-0137](0137-four-mode-postgresql-row-lock-matrix.md)

Replaces the 2-mode (`Exclusive`/`Shared`) row-lock mapping with the 4-mode PostgreSQL matrix (`KeyShare`, `Share`, `NoKeyUpdate`, `Update`).
