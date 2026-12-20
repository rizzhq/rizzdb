---
id: MS-0034
title: "PostgreSQL compatibility review: document every difference and decide whether it is a good choice"
status: done
created: 2026-12-14
closed: 2026-12-20
---

# MS-0034 — PostgreSQL compatibility review: document every difference and decide whether it is a good choice

## Goal

RizzDB aims at PostgreSQL compatibility for applications and ORMs, not at a clone
([ADR-0058](../adr/0058-layered-sql-dialect-postgresql-compatibility.md)). The
[compatibility matrix](../postgresql-compatibility.md) lists which features exist, but not how a
supported feature behaves differently. Those differences surface one at a time in audits (for
example every integer being `int8` on the wire, or `SUM` result types) and get decided ad hoc.

At the end of this milestone every known behavioural difference from PostgreSQL in a supported
feature is written down in one place, with the case that shows it, its effect on a client, and a
decision: keep it (with the reason it is a good choice for RizzDB), or close it (an issue).

## Exit criteria

Agreed with the user at activation:

1. A difference catalogue in `docs/postgresql-compatibility.md` covering at least types and
   literals, expression and aggregate result types, NULL and comparison semantics, casts, DDL
   and constraints, transactions and isolation, catalog introspection, and the wire protocol
   (Describe/Bind/Execute/COPY/timeouts/errors).
2. Each entry has a minimal reproducing statement or wire sequence, both PostgreSQL 19 and RizzDB
   results (verified live against pinned PostgreSQL 19), the client-visible effect, and a decision:
   `keep` with a reason, or `close` (resolved in `MS-0034` or linked to an `ISS-XXXX`).
3. Every `keep` decision that is architectural (e.g. one integer width in storage/expressions or
   literal typing rules) is recorded or amended in an accepted `ADR-NNNN`.
4. Each catalogued difference is covered by an automated test that pins the documented behaviour
   (an in-tree Rust/wire test, a `verify-pg-compat.py` case, or a machine-checked `pg_regress` /
   `pg_isolation` `@skip[...]` annotation), so a change in either direction is seen in CI.
5. All 12 queued compatibility, protocol, and `EXPLAIN` issues (`ISS-neax`, `ISS-tvpm`, `ISS-yryk`,
   `ISS-cajm`, `ISS-07x4`, `ISS-g946`, `ISS-hn93`, `ISS-vper`, `ISS-y4y6`, `ISS-33jz`, `ISS-8dq7`,
   `ISS-9qex`) are closed (matched to PostgreSQL 19 or closed as an explicit `keep` with ADR and
   pinning test), and hosted `nightly.yml` (including `pg-compat` and `orm-compat`) is 100% green
   on the closing commit.

## Protocol

- **Reference database:** Pinned PostgreSQL 19 (`scripts/verify-pg-compat.py --expect-pg-major 19`).
- **Corpora audited in `ISS-mqxj`:**
  1. All 32 `tests/pg_regress/*.sql` files, 7 `tests/pg_isolation/*.spec` files, and all existing
     `@skip[...]` annotations (separating supported-feature behavioural differences from unimplemented
     features and non-goals).
  2. Live `scripts/verify-pg-compat.py` (`pg-regress`, `tlp-4way`, `isolation`, `pgwire`,
     `sqlsmith`) and skipped upstream ORM checks in `scripts/verify-orm-compat.py`.
  3. All known audit findings and reproducers in `docs/reviews/` plus all 12 queued `MS-0034`
     issues, re-verified live against PostgreSQL 19 and current `rizzdb-server`.
  4. Targeted differential probes across all 8 catalogue areas.
- **Catalogue entry and decision workflow:** Every reproduced difference in a supported feature
  enters the `docs/postgresql-compatibility.md` catalogue during `ISS-mqxj` with minimal repro,
  live PG 19 vs. RizzDB output, and client-visible effect. After `ISS-mqxj`, the coordinator pauses
  once with the user to sign off on non-obvious architectural `keep` vs. `close` decisions
  (specifically `ISS-hn93` integer width typing and `ISS-g946` untyped string literal coercion,
  plus any newly surfaced architectural trade-offs), then executes all remaining `MS-0034` issues
  continuously through milestone review.

## Scope

In scope: differences in features RizzDB supports today, existing `planned`/`non-goal` annotations
re-checked for whether the decision still holds, and the known PostgreSQL dialect, wire-protocol,
and `EXPLAIN` compatibility gaps queued for this review:

- Catalogue & decisions (`ISS-mqxj`, `ISS-208r`);
- Wire protocol, extended query, and streaming timeout behaviour (`ISS-neax`, `ISS-yryk`,
  `ISS-9qex`);
- SQL dialect, scoping, typing, and literal semantics (`ISS-tvpm`, `ISS-cajm`, `ISS-hn93`,
  `ISS-g946`, `ISS-07x4`, `ISS-vper`, `ISS-y4y6`);
- `EXPLAIN` parity for supported queries (`ISS-33jz`, `ISS-8dq7`).

Out of scope: building missing SQL features (`MS-0023` and later), unless a difference is cheap and
clearly worth closing inside the review.

## Outcome

All 14 `MS-0034` issues (`ISS-mqxj`, `ISS-33jz`, `ISS-8dq7`, `ISS-07x4`, `ISS-neax`, `ISS-9qex`,
`ISS-cajm`, `ISS-tvpm`, `ISS-hn93`, `ISS-g946`, `ISS-yryk`, `ISS-vper`, `ISS-y4y6`, `ISS-208r`)
are `done`. Hosted `nightly.yml` run
[50644490996](https://github.com/rizzhq/rizzdb/actions/runs/50644490996) on `e3095b1` passed 17/17
executed jobs (0 failures, `macos-smoke-retry` skipped).

### Exit criteria verdicts

1. **8-area difference catalogue in `docs/postgresql-compatibility.md` — `MET`.**
   Section 7 of [docs/postgresql-compatibility.md](../postgresql-compatibility.md) catalogues all 41
   behavioural differences (`DIFF-01` through `DIFF-41`) across all 8 required areas: Types &
   Literals (`DIFF-01`–`DIFF-10`), Expression & Aggregate Result Types (`DIFF-11`–`DIFF-20`), NULL
   & Comparison Semantics (`DIFF-21`–`DIFF-23`), Casts (`DIFF-24`–`DIFF-25`), DDL & Constraints
   (`DIFF-26`–`DIFF-30`), Transactions & Isolation (`DIFF-31`–`DIFF-33`), Catalog Introspection
   (`DIFF-34`–`DIFF-35`), and Wire Protocol (`DIFF-36`–`DIFF-41`). Zero `Pending` entries remain.
2. **Minimal repro, live PG 19 vs. RizzDB output, client-visible effect, and explicit decision per
   entry — `MET`.**
   Every one of the 41 entries (`DIFF-01`–`DIFF-41`) records its minimal reproducing SQL or wire
   sequence, verified live PostgreSQL 19.0 vs. RizzDB output, client-visible effect, and an explicit
   decision: **23 `close`** resolved in `MS-0034`, **1 `close`** deferred with a tracked issue
   (`DIFF-08` -> `ISS-bkqg`, `MS-0023` native SQL `ARRAY` columns), and **17 `keep`** with explicit
   rationale.
3. **Accepted or amended `ADR-NNNN` for every architectural `keep` decision — `MET`.**
   All 17 `keep` decisions are backed by accepted or amended ADRs:
   - [ADR-0026](../adr/0026-decimal-date-timestamp-and-one-type-dispatch.md) amended for native
     `Int16`/`Int32`/`Float32` storage & dispatch (`DIFF-01`, `DIFF-03`, `DIFF-04`, `DIFF-12`);
   - [ADR-0058](../adr/0058-layered-sql-dialect-postgresql-compatibility.md) amended for `SUM`
     fixed-width `int8` (`DIFF-11`), strict assignment/limit/zero rules (`DIFF-05`, `DIFF-16`,
     `DIFF-24`), and retained dialect/type/isolation/GUC choices (`DIFF-06`, `DIFF-07`, `DIFF-22`,
     `DIFF-26`, `DIFF-31`, `DIFF-32`, plus closures `DIFF-10`, `DIFF-18`, `DIFF-23`, `DIFF-28`,
     `DIFF-30`, `DIFF-34`);
   - [ADR-0062](../adr/0062-unified-sql-binder-slotid-ir-and-typecoercion.md) amended for untyped
     string literal coercion (`DIFF-02`) and exact `Int64`/`Float64` mixed comparison above 2^53
     (`DIFF-21`);
   - Existing [ADR-0005](../adr/0005-p0-foundation-and-durability.md) (`DIFF-27` immutable PKs,
     `DIFF-33` Snapshot Isolation FCW) and
     [ADR-0057](../adr/0057-virtual-pg-catalog-and-sql-introspection.md) (`DIFF-35` virtual
     catalog core OIDs).
4. **Automated pinning test for every catalogued difference — `MET`.**
   Every `DIFF-01`–`DIFF-41` entry cites and is pinned by an automated test in CI:
   `crates/rizzdb-server/tests/suite/pg_compat_diffs.rs` (live `pgwire` pins for all `keep`
   decisions and `ISS-208r` closures), `pgwire_extended.rs` / `pgwire_basic.rs`,
   `sqlstate_doc_parity.rs`, `crates/rizzdb-query/tests/fast/sql/{ddl_dml,scope_table,explain}.rs`,
   `crates/rizzdb-exec/src/tests.rs`, and 36 `tests/pg_regress/*.sql` + 8 `tests/pg_isolation/*.spec`
   suites verified against live PostgreSQL 19.0.
5. **All queued issues closed and hosted `nightly.yml` 100% green — `MET`.**
   All 12 queued issues plus both catalogue/decision issues (14/14 total) are `done`. Hosted
   `nightly.yml` run [50644490996](https://github.com/rizzhq/rizzdb/actions/runs/50644490996) on
   `e3095b1` passed 17/17 jobs:
   - `pg-compat`: **3,800 passed, 0 failed** (`pg-regress` 3,226/0 across 36 files in row + column
     layouts, `tlp-4way` 330/0, `isolation` 129/0 across 8 specs, `pgwire` 35/0, `sqlsmith` 80/0;
     111 categorized `@skip` tags; PCI 81.5%) against live PostgreSQL 19.0.
   - `orm-compat`: **322 passed, 51 skipped, 0 failed** (`sqlalchemy-upstream` 284/48/0,
     `sqlalchemy-orm` 9/3/0, `drizzle` 9/0/0, `sqlx` 6/0/0, `psql` 9/0/0, `psycopg` 5/0/0).
   - `full`, `storage-column`, `lsm-tiny`, `differentials`, `sim`, `sanitizers-asan`,
     `sanitizers-tsan`, `miri`, `fuzz-smoke`, `ltm-oracle`, `blackbox`, `real-fs-crash`,
     `pg-drivers`, and `macos-smoke`: all green.

## Retrospective

- **What went well:** Auditing all 8 areas upfront in `ISS-mqxj` and signing off once with the user
  on architectural trade-offs (native `int2`/`int4`/`float4` Level-2 typing, fixed-width `int8`
  `SUM`, strict assignment/limit/zero rules, exact `Int64`/`Float64` comparison, untyped string
  coercion without catalog OID hacks) let all 12 implementation issues execute cleanly in one
  continuous run without mid-milestone churn.
- **What hurt / took extra round-trips:** Hosted `nightly.yml` closeout caught four issues that
  `--pre-push` did not exercise: (1) `scripts/test-pg-drivers.py` Rust `tokio-postgres`/`sqlx`
  assertions expecting `i64` for `INT` columns after `ISS-hn93`, (2) `rizzdb-txn::diff`
  `schema_evolution::rejected_ddl_changes_nothing` expecting `InvalidSchema` instead of
  `NullViolation` after `ISS-208r`, (3) a genuine engine performance and memory regression in
  `crates/rizzdb-exec/src/vector.rs` where `Int16`/`Int32`/`Float32` expressions and `IN` lists fell
  back to row-by-row evaluation and cloned `TypedExpr` trees (caught by `rizzdb-bench::resource`
  `DeepExpressions` and `Conjunctions`), and (4) two pre-existing flakes (`scripts/real-fs-crash.py`
  hitting LazyFS's `strcasestr("-o")` bug ~1 in 37 runs, and `facade_and_server.rs` racing
  background FTS workers against `db.close().unwrap()` on an intentionally corrupted segment). All
  five friction observations from the milestone are recorded in
  [docs/suggestions.md](../suggestions.md) for triage at sign-off.

