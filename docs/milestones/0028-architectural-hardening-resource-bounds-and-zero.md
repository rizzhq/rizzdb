---
id: MS-0028
title: "Architectural hardening, resource bounds, and zero-P0 audit"
status: done
created: 2026-12-12
closed: 2026-12-13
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

## Outcome

All **50 / 50** `MS-0028` issues are **`done`** (all 13 initial architectural hardening waves,
36 issues discovered and fixed across 17 fresh-agent Red-Team rounds, and `ISS-039y` for nightly
closeout findings), backed by permanent regression and adversarial tests across both `Lsm` and
`Column` storage layouts and 1 new + 7 amended ADRs (`ADR-0060`, plus amendments to `ADR-0012`,
`ADR-0014`, `ADR-0025`, `ADR-0051`, `ADR-0055`, `ADR-0056`, `ADR-0058`):

### Delivered architectural waves & hardening

- **Atomic DDL & transactional DDL (`ISS-ef80`, `ISS-acg9`, `ISS-vaqg`, `ADR-0012`, `ADR-0060`):**
  Single-frame `CatalogChange::Batch` WAL atomicity for `DROP TABLE`/`TRUNCATE`, synchronous
  `CREATE UNIQUE INDEX` validation/publication (`23505` on conflict), and true transactional DDL
  via staged catalog overlay + paired WAL framing (`commit_pair`), including reopened unique-index
  fencing scoped cleanly to transactional/FK builds (`ISS-039y`).
- **Systemic resource bounds, linear-time regex & server liveness (`ISS-htvw`, `ISS-x22a`, `ISS-1mns`, `ADR-0055`):**
  Iterative linear-time Thompson NFA regex engine, non-cloning parser AST + AST node/depth/chain
  budgets, end-to-end `QueryMemoryPool` + cooperative `statement_timeout` enforcement across joins,
  expressions, codecs, and JSON/FTS/bitmap structures, plus resilient `rizzdb-server` accept loops
  and safe default connection/pre-auth/idle-in-txn limits.
- **Unified atomic `COPY`, incremental savepoints & LSM/column invariants (`ISS-xzwx`, `ISS-3y66`, `ISS-fb58`, `ADR-0014`, `ADR-0025`, `ADR-0051`):**
  Always-atomic `COPY FROM STDIN` with bounded memory and full `CHECK`/`FK` parity, $O(1)$/$O(\Delta)$
  undo-log savepoints, L1 non-overlapping run compaction invariants, tiled `JsonShredded` decoding
  with `O(1)` tight-zone finiteness checks, bounded FTS/JSON-bitmap sidecar memory and delta-rebasing
  persistence, and SWAR `find_bytes` borrow-verification fix (`ISS-039y`).
- **SQL binding, type bounds & PostgreSQL semantic parity (`ISS-j1x4`, `ISS-6v2t`, `ISS-gann`, `ADR-0056`, `ADR-0058`):**
  Structured `ARRAY` values, enforced PG type bounds (`SMALLINT`/`INT`/`VARCHAR(n)`/`CHAR(n)`),
  unified identifier case-folding, exact `DECIMAL`/JSON numeric handling, `NaN`/`Infinity` parity,
  aligned `SQLSTATE` codes (incl. `22023` for invalid `\x` bytea hex), and resolved correlated
  subquery/fast-path/branch-coercion/FTS-alias bugs.

### Exit criteria & verification evidence

1. **All milestone issues `done`:** 50 / 50 `done` (`scripts/records.py check` clean).
2. **All `docs/reviews/2026-12-12-claude/` reproducers pass (17 / 17 against release `rizzdb-server` + live PostgreSQL 16):**
   - `unique_index_backfill.py` (0 dups), `ddl_crash.py` (`drop` & `truncate`, 0 torn),
     `iso_constraints.py` (`row` & `column`, 34/34 each), `txn_scaling.py` (linear, `0.18 ms/update`
     vs PG 16 `0.23 ms/update` at `n=8000`), `server_liveness.py all` (`FAILED: none`),
     `wire_fuzz.py all --iters 100` (`failures: none`, 0 panics), `crash_bank.py` (`row` & `column`,
     0 problems), `backup_probe.py` (0 problems), `index_fuzz.py --rounds 50` (`3000 queries, diffs=0`
     vs PG 16), `storage_faults.py bitflip` (`silent/fatal: none`), and `sql_diff.py` (`semantics.sql`
     `row`/`column`, `txn.sql`, `audit2.sql`: 0 P0/P1 findings).
3. **Iterative fresh-agent Red-Team audit loop (`ISS-ppnd`) — NOT MET (waived by explicit user decision after Round 17):**
   - Completed **17 consecutive rounds** across all 4 domains. Domain 4 (Server & pgwire) converged
     to **0 P0 / 0 P1** in Round 15 and Domain 2 (Txn & Indexes) reached **0 P0 / 1 P1** in Round 17
     (tracked as `ISS-xctj` under `MS-0029`), but Round 17 still found **2 P0s** in Domain 1
     (`ISS-0b2s`) and **3 P0s + 6 P1s** in Domain 3 (`ISS-h5e5`).
   - All Round 17 findings were fixed, but **no final verification round completed with zero
     confirmed P0 findings across all 4 domains**. Per explicit user decision, `MS-0028` stops here
     with Exit Criterion 3 unmet so structural consolidation (`MS-0029`) can eliminate the remaining
     duplicated execution/sidecar/budget paths before a fresh post-consolidation 4-domain Red-Team
     verification milestone.
4. **Push CI & full `nightly.yml` green on final code commit `91bf0d2`:**
   - Push CI: 4 / 4 green (`CI`, `PG Drivers E2E`, `Deploy demo`, `Records`).
   - Hosted `nightly.yml` ([run 49148048245](https://github.com/rizzhq/rizzdb/actions/runs/49148048245)):
     **9 / 9 jobs green** — `full` (`14m59s`, incl. release-checked nextest, doctests,
     `clippy --release`, `loom`, `shuttle`, rustdoc, `--no-default-features`, bench-plain),
     `lsm-tiny` (`8m56s`), `storage-column` (`11m51s`), `differentials` (`4m30s`), `fuzz-smoke`
     (`4m52s`), `pg-compat` (`1m13s`, 3,336/3,336 vs live PG 19), `orm-compat` (`1m45s`),
     `pg-drivers` (`1m0s`), and `macos-smoke` (`57s`).
5. **Suggestion box:** 5 open entries in [docs/suggestions.md](../suggestions.md) ready for triage at
   milestone close sign-off.

## Retrospective

- **What worked well:**
  - Running fresh-context, domain-partitioned Red-Team auditors (Storage & Durability, Txn & Indexes,
    SQL & Semantics, Server & pgwire) without prior-review bias consistently uncovered deep edge
    cases (codec bombs, reopen races, SWAR borrow bugs, SQL fast-path divergences) and converged
    Domain 4 to zero findings and Domain 2 to zero P0s.
  - Distilling that audit cadence into `docs/development-process.md` and enforcing the living-docs
    rule (no historical clutter in active guides) improved process clarity for future milestones.
  - Requiring a full 9-job `nightly.yml` run before closeout caught 3 real issues missed by fast
    push CI (`like.rs` SWAR borrow false positive, re-entrant `gc()` inside `CloseState::gate`, and
    reopened online-vs-transactional unique index fencing).
- **What caused recurring friction & shaped `MS-0029`:**
  - The SQL frontend's parallel execution paths (`vec_expr`, `expr_eval`, `subquery`, `fts_pushdown`,
    `join`) and duplicated sidecar store logic (FTS vs `JsonBitmap`) were the single biggest source
    of late-round Red-Team bugs — directly motivating structural consolidation in `MS-0029` before
    running another Red-Team verification milestone.
  - Unread `subprocess.PIPE` on `LivePostgres` in `scripts/verify-pg-compat.py` caused a silent 20-minute
    deadlock in `nightly.yml` until redirected to a temp file (`stderr.log`).
  - Fast release-checked runners in `storage-column` exposed wall-clock/memory-cap races in
    `statement_timeout` tests whenever a non-streaming join allocated output rows before the timer
    fired; using zero-output predicates inside the join loop made the test CPU-speed-independent.

