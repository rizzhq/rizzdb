---
id: MS-0034
title: "PostgreSQL compatibility review: document every difference and decide whether it is a good choice"
status: active
created: 2026-12-14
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
