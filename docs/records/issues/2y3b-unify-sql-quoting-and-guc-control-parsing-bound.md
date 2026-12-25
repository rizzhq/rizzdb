---
id: IS-2y3b
title: "Unify SQL quoting and GUC/control parsing, bound SqlBinder view DAGs, chunk insert_rows, and meter/fuzz COPY"
status: planned
priority: P1
milestone: MS-0049
depends: []
created: 2026-12-25
---

# IS-2y3b — Unify SQL quoting and GUC/control parsing, bound SqlBinder view DAGs, chunk insert_rows, and meter/fuzz COPY

## Goal

Eliminate duplicate SQL/GUC/auth implementations and binder/wire resource-bound bypasses across
`sql`, `query`, `server-ops`, and `wire-copy`
([`2026-12-25-bars-baseline.md`](../reviews/2026-12-25-bars-baseline.md), Findings #3, #6, #7, #9):

1. **`sql` & `query` (Findings #3, #7):**
   - Export a single public SQL identifier/qualified-name quoter from `rizzdb-sql` and route
     `crates/rizzdb-query/src/sql/pg_catalog.rs:790-854` (fixing hardcoded `public.`) and
     `crates/rizzdb-server/src/copy.rs:840-859` through it (`ADR-0105`).
   - Fix the `* 1000` OID stride collision in `pg_catalog.rs:51-61` and add `check_cancel()` to
     catalog view materialization.
   - Add a total view-expansion / bound-node cap and `&Resources` cancel hook in `SqlBinder`
     (`crates/rizzdb-sql/src/ir.rs:3122-3172`) to prevent exponential view-DAG DoS, plus view-DAG
     seeds in `fuzz_sql_bytes`.
2. **`server-ops` (Finding #6):**
   - Unify GUC/control SQL parsing and `allow_maintenance` gating (`42501` uniformly including
     `VERIFY`) into one shared path in `rizzdb-query` used by both embedded `Connection` and
     `rizzdb-server`, fixing `SET LOCAL statement_timeout` scoping across `COMMIT`/`ROLLBACK`/
     savepoints, and add an embedded-vs-server GUC parity test inside transactions.
   - Chunk `Database::insert_rows_with_durability` (`crates/rizzdb/src/lib.rs:784-794`) in 256-row
     batches for `!all_live || has_bounds` with a memory-bounded bulk-insert test, and drop
     plaintext `AuthConfig.password` once `ScramVerifier` is derived.
3. **`wire-copy` (Finding #9):**
   - Switch `handle_copy_to_stdout` (`crates/rizzdb-server/src/copy.rs:976-977`) to metered
     `TrackedBuf` (and avoid full-frame unmetered copy in `write_msg` at `wire.rs:1420-1425`),
     add a `COPY TO STDOUT` N-vs-4N drift test in `alloc_telemetry.rs`, and seed `pgwire_protocol`
     fuzzing with `COPY` framing and X.509 DER inputs (`scram.rs:425-464`).

## References

- `docs/records/reviews/2026-12-25-bars-baseline.md` (Findings #3, #6, #7, #9).
