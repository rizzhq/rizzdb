---
id: ISS-208r
title: "Decide keep or close for each catalogued PostgreSQL difference and pin it with a test"
status: done
priority: P2
milestone: MS-0034
depends: [ISS-mqxj]
created: 2026-12-14
adrs: [ADR-0062, ADR-0058]
closed: 2026-12-20
---

# ISS-208r — Decide keep or close for each catalogued PostgreSQL difference and pin it with a test

## Goal

For each entry of the difference catalogue (ISS-mqxj), decide `keep` (with the reason it is a
good choice for RizzDB; an ADR when architectural) or `close` (an issue), and pin the
documented behaviour with a test so a change in either direction is noticed (MS-0034 criteria
2–4).

Done when no catalogue entry lacks a decision and a test.

## Outcome

Finalized every entry (`DIFF-01`–`DIFF-41`) of the behavioural difference catalogue in
`docs/postgresql-compatibility.md`, closed the remaining small dialect/protocol gaps, recorded
every architectural `keep` decision in `ADR-0058` / `ADR-0062`, cleaned up all stale skip
annotations, and pinned every catalogued behaviour with automated tests:

1. **Closed remaining small gaps:**
   - **`DIFF-10`:** Added PostgreSQL 16+ radix integer literals (`0x`/`0o`/`0b`), `_` digit
     separators, trailing-junk rejection, and `E'...'`/`e'...'` escape string literals in
     `crates/rizzdb-sql/src/lexer.rs` (verified against live PG 19 in `tests/pg_regress/expressions.sql`).
   - **`DIFF-23`:** Mapped operator, datatype-mismatch, and grouping errors (`42883`, `42804`,
     `42803`) alongside `42P10`, `42702`, and `42712` in `crates/rizzdb-server/src/wire.rs` and
     rejected direct aggregate expressions in `GROUP BY` (`crates/rizzdb-sql/src/grouping.rs`);
     restored `-- @sqlstate` on typed `TEXT` comparisons in `tests/pg_regress/expressions.sql`.
   - **`DIFF-28`:** Allowed `ALTER TABLE t ADD COLUMN c <type> NOT NULL` (without `DEFAULT`) on
     empty tables with FCW concurrent-insert protection (`crates/rizzdb-core/src/schema.rs`,
     `crates/rizzdb-txn/src/txn/ddl.rs`) and raised `Error::NullViolation` (`23502`) on non-empty
     tables (verified in `tests/pg_regress/constraints.sql` and `sqlstate_doc_parity.rs`).
2. **Stale skip annotation cleanup:** Removed/updated all stale skip annotations and comments across
   `tests/pg_regress/{transactions.sql, join.sql, json.sql, expressions.sql}`,
   `tests/pg_isolation/delete-abort-savept.spec`, and `scripts/verify-orm-compat.py`
   (`scripts/check-scripts.py` green).
3. **ADRs & Catalogue:** Amended `ADR-0062` (clarifying `DIFF-21` exact `Int64`/`Float64` comparison
   above 2^53) and `ADR-0058` (recording `DIFF-06`, `DIFF-07`, `DIFF-22`, `DIFF-26`, `DIFF-32`,
   `DIFF-35` `keep` decisions and `DIFF-10`/`DIFF-23`/`DIFF-28` closures). Updated Sections 2, 4, 6
   (36 `pg_regress` files, 8 `pg_isolation` specs, 111 `@skip` tags), and 7.1–7.8 of
   `docs/postgresql-compatibility.md` (zero `Pending` entries; 25 `close` including 24 resolved in
   `MS-0034` and `DIFF-08` tracked in `ISS-bkqg`, 16 `keep` backed by ADRs) and removed Section 7.9.
4. **Automated pinning tests:** Added `crates/rizzdb-server/tests/suite/pg_compat_diffs.rs` pinning
   all `keep` decisions and `ISS-208r` closures over live `pgwire` alongside `pg_regress` (3,226/0),
   `sqlstate_doc_parity.rs`, `pgwire_extended.rs`, `ddl_dml.rs`, `scope_table.rs`, `explain.rs`, and
   `rizzdb-exec/src/tests.rs`.

