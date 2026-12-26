---
id: IS-2y3b
title: "Unify SQL quoting and GUC/control parsing, bound SqlBinder view DAGs, chunk insert_rows, and meter/fuzz COPY"
status: done
priority: P1
milestone: MS-0049
depends: []
created: 2026-12-25
adrs: [ADR-0109, ADR-0111]
closed: 2026-12-26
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

## Outcome

Closed all four findings across `sql`, `query`, `server-ops`, and `wire-copy`:

1. **Canonical SQL quoting, disjoint `pg_catalog` OIDs, and bounded `SqlBinder`:**
   - Exported `quote_sql_ident`, `quote_sql_ident_if_needed`, `quote_qualified_ident`,
     `quote_qualified_ident_if_needed`, and `quote_sql_table_ref` from `rizzdb-sql` (re-exported
     via `rizzdb-query`) and routed `ir.rs`, `pg_catalog.rs` (`pg_get_indexdef` /
     `pg_get_constraintdef`, fixing hardcoded `public.`), and `copy.rs` through them (`ADR-0105`,
     `ADR-0109`).
   - Replaced `* 1000` OID stride ranges in `pg_catalog.rs` with non-overlapping 64-bit tagged
     OIDs and wired `check_cancel()` into catalog view materialization and `SqlBinder` (with
     `MAX_VIEW_EXPANSIONS = 64` and `MAX_BOUND_NODES = 32_768`), plus `view_dag_bomb` in
     `fuzz/corpus/sql_frontend/`.
2. **Unified GUC/control parsing, transactional `statement_timeout`, chunked `insert_rows`, and `RuntimeAuth`:**
   - Added `statement_timeout` to the 4-state transactional `GucStack` in `SessionGucs`
     (server-capped by `max_statement_timeout`), extracted unified `parse_guc_sql_command` and
     `check_maintenance_allowed` (uniform `42501` including `VERIFY`) into
     `crates/rizzdb-query/src/guc_sql.rs`, and deleted duplicated parsers from
     `crates/rizzdb/src/lib.rs` and `crates/rizzdb-server/src/protocol/control.rs` (`ADR-0109`).
   - Chunked `Database::insert_rows_with_durability` in 256-row batches for all table layouts
     including dropped columns and bounded types, and replaced `Option<AuthConfig>` with
     `Option<RuntimeAuth>` so SCRAM drops plaintext passwords immediately after startup verifier
     derivation (`ADR-0111`).
3. **Metered `COPY TO STDOUT`, direct `write_msg` framing, and `pgwire` fuzz seeds:**
   - Switched `handle_copy_to_stdout` to metered `TrackedBuf` + `Reservation`-metered scalar
     scratch with post-flush shrink, removed the unmetered full-frame heap copy in `write_msg`
     for payloads `> 512` B, added `copy_to_stdout_n_vs_4n_stays_bounded_and_metered` in
     `alloc_telemetry.rs`, and compiled/seeded `COPY` framing + RFC 5929 X.509 DER inputs
     (`pgwire_copy_in_out`, `pgwire_x509_der_sha256`, `pgwire_x509_der_ecdsa`) in
     `fuzz/corpus/pgwire_protocol/`.
4. **Verification & structural delta:**
   - `scripts/check-closeout.py --pre-push` (`16/16` build + `7/7` run: all nextest ci, `3897/3897`
     PG 19 compat, `433/433` SQLAlchemy/psycopg, `bench-smoke`, Loom, Shuttle), `alloc_telemetry`
     (`5/5`), and `release-checked` `fuzz_corpus` smoke all pass.
   - Health deltas: `query` `Det-Struct` `6.7 -> 6.8`; `server-ops` prod LOC `8,318 -> 8,052`
     (`Det-Struct` `7.2 -> 7.3`); `sql` `dup_intra` `19.0% -> 18.8%`; `wire-copy` `dup_intra`
     `20.1% -> 19.9%`.
