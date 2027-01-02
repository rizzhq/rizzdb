# ADR-0137 — Four-mode PostgreSQL row-lock matrix

- **Status:** accepted
- **Created:** 2027-01-02
- **Amends:** [ADR-0082](0082-row-locks-in-a-lock-table-of-the-transaction.md)

## Context

[ADR-0082](0082-row-locks-in-a-lock-table-of-the-transaction.md) collapsed PostgreSQL's four row-level lock strengths (`FOR UPDATE`, `FOR NO KEY UPDATE`, `FOR SHARE`, `FOR KEY SHARE`) into two modes (`Exclusive` and `Shared`). Under that coarse mapping, a foreign-key `FOR KEY SHARE` lock needlessly blocked concurrent non-key `UPDATE` and `FOR NO KEY UPDATE` statements on the parent row, breaking PostgreSQL concurrency expectations for parent/child OLTP workloads.

## Decision

1. **Four distinct `RowLockMode` strengths:** Replace the 2-mode collapse with `KeyShare`, `Share`, `NoKeyUpdate`, and `Update` using the standard PostgreSQL symmetric compatibility matrix:
   - `KeyShare` conflicts only with `Update`.
   - `Share` conflicts with `NoKeyUpdate` and `Update`.
   - `NoKeyUpdate` conflicts with `Share`, `NoKeyUpdate`, and `Update`.
   - `Update` conflicts with all four modes.
2. **DML lock strength selection:**
   - `DELETE` and `UPDATE` modifying any primary-key or unique-index column acquire `Update`.
   - `UPDATE` modifying only non-key columns acquires `NoKeyUpdate`, allowing concurrent `FOR KEY SHARE` readers without blocking.
   - `SELECT ... FOR UPDATE | FOR NO KEY UPDATE | FOR SHARE | FOR KEY SHARE` acquires its exact requested mode.
3. **Per-holder mode tracking and upgrade semantics:** Each row-lock table entry tracks `(TxnId, RowLockMode)` per holder. Re-locking a row upgrades a transaction's existing mode to the stronger of the two (`max` on the compatibility lattice), checking conflicts only against *other* holders before waiting.
4. **Escalation & savepoints unchanged:** Table-level lock escalation preserves the strongest held mode on the table; acquired locks remain held across `ROLLBACK TO SAVEPOINT` until transaction end.

## Alternatives considered

- **Keep the 2-mode `Exclusive`/`Shared` mapping:** Simpler lock entry state, but stalls non-key parent updates whenever any child transaction holds `FOR KEY SHARE`.
- **Encode row locks inside MVCC row headers (PostgreSQL `MultiXact`):** Adds persistent header complexity and vacuum overhead unnecessary for RizzDB's single-node in-memory lock table.

## Consequences

- `FOR KEY SHARE` and non-key `UPDATE` / `FOR NO KEY UPDATE` proceed concurrently on the same row, matching PostgreSQL's row-lock compatibility matrix.
- Wait-for deadlock detection and FIFO wakeups evaluate per-holder mode compatibility rather than a single entry-wide mode flag.

*Current specification:* [MVCC & Transactions](../internals/mvcc-and-transactions.md).
