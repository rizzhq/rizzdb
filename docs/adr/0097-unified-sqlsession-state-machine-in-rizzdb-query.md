# ADR-0097 — Unified SqlSession state machine in rizzdb-query

- **Status:** accepted
- **Created:** 2026-12-22
- **Amends:** [ADR-0056](0056-catalog-persistence-for-sql-defaults-and-check.md), [ADR-0061](0061-unified-ddl-engine-commitfence-and-copy-insert.md), [ADR-0082](0082-row-locks-in-a-lock-table-of-the-transaction.md), [ADR-0096](0096-native-uuid-and-timestamptz-copy-to-stdout.md)
- **Amended by:** [ADR-0109](0109-transactional-guc-stack-unified-constraints-and.md), [ADR-0112](0112-pull-based-resumable-portals-and-embedded-facade.md)
- **Related:** [ADR-0039](0039-owned-sessions-and-engine-close.md), [ADR-0060](0060-transactional-ddl-via-staged-catalog-overlay-and.md)

## Context

Transaction block state (`Idle`/`Implicit`/`Explicit`/`Aborted`), savepoint stacks, session GUCs,
per-session sequence state (`currval`/`lastval`), and [ADR-0082](0082-row-locks-in-a-lock-table-of-the-transaction.md) lock-wait retries were duplicated
across `rizzdb-server` (`protocol.rs`) and embedded `rizzdb::Connection`, while retry eligibility
depended on a hand-maintained `txn_snapshot_used` boolean in `protocol.rs`. Statement kinds outside
`execute_prepared_sql` (`COPY FROM STDIN`, `SAVEPOINT`, streaming `SELECT`, `COPY TO STDOUT`,
embedded paths) missed the flag or skipped implicit transactions, causing silent row loss or
savepoint panics on lock-wait retries and embedded/wire divergence.

## Decision

1. **Single `SqlSession` in `rizzdb-query`:** Move `TxnBlockState` (`Idle`, `Implicit`, `Explicit`,
   `Aborted`, modeling PostgreSQL `TBlockState`), the savepoint stack, `SessionGucs` / `GucValues`,
   `SessionSeqState`, and [ADR-0082](0082-row-locks-in-a-lock-table-of-the-transaction.md) lock-wait retry into `rizzdb_query::SqlSession`. `SqlSession`
   holds a `Weak<Engine>` so idle embedded connections do not pin `Database::close`. Both
   `rizzdb-server::SessionState` and `rizzdb::Connection` delegate transaction lifecycle and SQL
   execution to `SqlSession`.
2. **Engine-derived retry eligibility (`Txn::can_retry_fresh_snapshot`):** Track `snapshot_used`
   inside `TxnMutableState` (automatically cleared on `rollback_to_fresh_snapshot` and marked by
   `Txn::savepoint`, `SqlSession::execute_prepared` on both success and non-retried failure,
   streaming `SELECT` before row 0, and `COPY FROM STDIN` / `COPY TO STDOUT` before row 0).
   Callers sample `tx.can_retry_fresh_snapshot()` (`!snapshot_used && !has_changes &&
   savepoints.is_empty() && !has_row_locks`) **before** executing a statement and allocate a fresh
   `Statement` (preserving the original wall-clock deadline) per retry attempt.
3. **Uniform implicit transactions and locking queries:** Multi-statement Simple Query and Extended
   Query pipelines open `TxnBlockState::Implicit` for all non-maintenance SQL statements (including
   `SELECT` and `SELECT ... FOR UPDATE/SHARE`). `Parsed::is_locking_select()` recursively inspects
   CTEs, derived tables, subqueries, unions, and `EXPLAIN ANALYZE` so all locking queries run in a
   read-write transaction with [ADR-0082](0082-row-locks-in-a-lock-table-of-the-transaction.md) retry across both embedded and wire APIs.
4. **Table-scoped catalog stability for `COPY`:** `Catalog::table_schema_unchanged_since(from, to,
   table)` checks only the target table's `TableDef` and index lifecycle events in `(from, to]` so
   concurrent DDL on unrelated tables never spuriously aborts `COPY` with `40001`.

## Alternatives considered

- **Patch individual protocol handlers in `protocol.rs`:** leaves embedded `Connection` and
  `Database` divergent and relies on every future statement handler remembering to flip a wire-layer
  flag.
- **Hold `Arc<Engine>` inside `SqlSession`:** would break embedded `Connection`'s documented
  guarantee that an idle connection does not prevent `Database::close` from releasing `LOCK`.

## Consequences

- `rizzdb-server`, embedded `rizzdb::Connection`, and direct deterministic/model tests drive the
  same `SqlSession` state machine with identical savepoint, locking, and retry semantics.
- Adding a new SQL statement kind cannot silently bypass fresh-snapshot safety because retryability
  is derived from `Txn` state rather than an opt-in wire flag.

## Amendments

### 2026-12-23 — [ADR-0109](0109-transactional-guc-stack-unified-constraints-and.md)

Upgrades `SqlSession`'s `SessionGucs` to the 4-state transactional `GucStack` and adds RAII `StmtSavepointGuard`.

### 2026-12-23 — [ADR-0112](0112-pull-based-resumable-portals-and-embedded-facade.md)

Wires embedded `rizzdb::Connection` `SET`/`SET LOCAL`/`RESET`/`SHOW`/`DISCARD` commands and `cancel_handle()` onto `SqlSession`.
