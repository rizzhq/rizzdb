---
id: MS-0028
title: "Architectural hardening, resource bounds, and zero-P0 audit"
status: active
created: 2026-12-12
---

# MS-0028 — Architectural hardening, resource bounds, and zero-P0 audit

## Goal

Eliminate the recurring classes of P0/P1 defects surfaced by independent reviews
([2026-12-12-claude](../reviews/2026-12-12-claude.md)) through root-cause architectural fixes
rather than point patches, and validate the hardened engine through repeated fresh-agent
Red-Team review rounds until a full independent pass reports zero P0 defects:

1. **Atomic DDL & synchronous constraint publication:**
   - Single-frame atomic WAL batching for multi-step DDL (`DROP TABLE`, `TRUNCATE`, `CREATE TABLE`,
     `ALTER TABLE`) with crash-atomicity tests (`ISS-ef80`).
   - Synchronous `CREATE UNIQUE INDEX` validation and publication (returning `23505` on conflict
     with no silent background drop or enforcement race window, `ISS-acg9`).
   - Explicit, non-destructive transactional DDL contract inside `BEGIN ... ROLLBACK` (`ISS-vaqg`).
2. **Systemic resource bounds, cancellation & server liveness:**
   - Linear-time iterative Thompson NFA regex engine (zero new dependencies, no stack overflow,
     cooperative `QueryMemoryPool` & cancellation, `ISS-htvw`).
   - Non-cloning parser AST + AST node budget (`IS [NOT] TRUE/FALSE`, `BETWEEN`, `IN`) and full
     `QueryMemoryPool` + per-row cancellation enforcement across all allocating scalar/string/JSON
     expressions (`ISS-x22a`).
   - Resilient `rizzdb-server` accept loops (`EMFILE`/`ENFILE` backoff), separate pre-auth slot
     limits, safe default idle-in-txn / connection timeouts, and prepared-statement memory
     accounting (`ISS-1mns`).
3. **Unified atomic write / `COPY` pipeline, incremental savepoints & compaction invariants:**
   - Always-atomic `COPY FROM STDIN` (no silent non-atomic `BestEffort` batched fallback), bounded
     `COPY` row/buffer memory and timeout, and unified `CHECK`/`FOREIGN KEY` enforcement across
     write paths (`ISS-xzwx`).
   - Incremental undo-log `Txn::savepoint` ($O(1)$ create, $O(\Delta)$ rollback) eliminating
     in-transaction $O(N^2)$ scaling and fixing embedded single-row `INSERT ... RETURNING`
     statement atomicity (`ISS-3y66`).
   - Fix non-contiguous L1 run overlap in `compact_all` and add L1 compaction invariant tests
     (`ISS-fb58`).
4. **SQL binding, fast-path invariants & PostgreSQL semantic parity:**
   - Structural resolution of silent wrong results across PK-range fast-path aliasing, correlated
     subquery derived-table scoping, `UNION` type unification before dedup, and `bytea` hex
     literals (`ISS-j1x4`).
   - PostgreSQL type bounds (`SMALLINT`/`INT`/`VARCHAR(n)`/`CHAR(n)`), unified identifier
     case-folding (unquoted lowercase, quoted exact), and proper user-error `SQLSTATE` codes
     (`ISS-6v2t`).
   - Structured `ARRAY` representation (replacing comma-joined text), `DECIMAL` exponent literals,
     untyped `json`/`bytea` literals, `NaN`/`Infinity`, JSON numeric precision, and remaining
     PostgreSQL semantic parity items (`ISS-gann`).
5. **Iterative Red-Team verification gate (`ISS-ppnd`):**
   - Run repeated independent fresh-agent code + black-box Red-Team audits across durability/DDL,
     resource bounds/liveness, transactions/storage/compaction, and SQL/planner correctness,
     fixing any newly discovered P0/P1 root causes until a complete round produces zero P0 findings.

## Exit criteria

1. All 13 milestone issues (`ISS-ef80`, `ISS-acg9`, `ISS-htvw`, `ISS-x22a`, `ISS-xzwx`,
   `ISS-1mns`, `ISS-j1x4`, `ISS-vaqg`, `ISS-3y66`, `ISS-fb58`, `ISS-6v2t`, `ISS-gann`,
   `ISS-ppnd`) are `done`, with permanent regression and adversarial tests covering every class of
   defect across both `row` and `column` storage.
2. Every reproducer from `docs/reviews/2026-12-12-claude/` passes (0 confirmed P0/P1 failures).
3. At least one final fresh-agent Red-Team audit round across all 4 domains (durability/DDL,
   server/liveness/resource bounds, transactions/storage/compaction, SQL/planner) completes with
   **zero confirmed P0 findings** on the hardened tree.
4. Push CI (`CI`, `PG Drivers E2E`, `Deploy demo`, `Records`) passes on every commit, and a full
   `nightly.yml` run passes on the milestone's final code commit.
5. Open entries in [docs/suggestions.md](../suggestions.md) are triaged at milestone close.

## Protocol

- For each architectural wave, inspect the full subsystem class before editing, write or amend
  ADRs (`scripts/records.py adr new|amend`) for any lasting format, catalog, protocol, or contract
  change, and add permanent regression/adversarial tests in the same commit.
- Verify each issue with `scripts/check-closeout.py --fast`, targeted crash / adversarial /
  differential / `shuttle` / `loom` tests as applicable, and `scripts/watch-ci.py` in the
  background after push; run a fresh-agent code review on concurrency, durability, or recovery
  changes.
- Execute iterative fresh-agent Red-Team audit rounds (no access to prior reviews) after the
  hardening waves, filing and fixing root causes for any new P0/P1 findings until a full pass is
  P0-clean.
- Trigger `gh workflow run nightly.yml` on the milestone-closing commit and require all matrix
  jobs green before milestone close sign-off.

## Scope

**In scope:** All 15 findings from [2026-12-12-claude](../reviews/2026-12-12-claude.md), their
underlying architectural root causes (DDL WAL atomicity, synchronous index validation, DDL-in-txn
contract, linear-time regex, parser/expression/COPY resource bounds, server liveness/defaults,
undo-log savepoints, L1 compaction invariants, SQL binding/fast-paths, type bounds, identifier
case-folding, structured arrays, PG semantic parity), and iterative Red-Team audits.

**Out of scope:** New analytical scaling features (`MS-0010`), window functions / views /
`WITH RECURSIVE` (`MS-0023`), GCP deployment ops (`MS-0024`), and replication/PITR (`MS-0025`).
