---
id: ISS-ppnd
title: "Iterative independent Red-Team audit rounds and zero-P0 verification gate"
status: done
priority: P1
milestone: MS-0028
depends: [ISS-ef80, ISS-acg9, ISS-htvw, ISS-x22a, ISS-xzwx, ISS-1mns, ISS-j1x4, ISS-vaqg, ISS-3y66, ISS-fb58, ISS-6v2t, ISS-gann]
created: 2026-12-12
closed: 2026-12-13
---

# ISS-ppnd — Iterative independent Red-Team audit rounds and zero-P0 verification gate

## Goal

After all `MS-0028` architectural hardening issues land, verify that no hidden P0 or critical P1
defects remain by running repeated fresh-agent independent Red-Team audits (clean context, without
reading prior reviews) across four domains:

1. **Durability, recovery & DDL atomicity** (crash injection, WAL rollover, backup, `SIGKILL`).
2. **Server liveness, protocol & resource bounds** (adversarial SQL, regex, `COPY`, `pgwire`,
   FD/connection/memory exhaustion, cancellation).
3. **Transactions, isolation, storage & compaction** (MVCC/FK/UNIQUE races, savepoints, L0/L1
   compaction, `bulk_load`, row/column parity).
4. **SQL frontend, binder, planner fast-paths & PostgreSQL semantics** (differential fuzzing
   against PostgreSQL, aliasing/scoping, types, arrays, JSON, FTS).

Any newly discovered P0/P1 defect is filed and fixed structurally (not patched), and the Red-Team
audit is repeated until a full pass reports **zero confirmed P0 findings**, alongside passing all
reproducers in `docs/reviews/2026-12-12-claude/` and full CI/nightly gates.

## Outcome

Executed **17 consecutive fresh-agent independent Red-Team audit rounds** across all 4 engine
domains (Storage & Durability, Transactions & Indexes, SQL & Semantics, Server & pgwire), filing
and fixing 36 hardening issues structurally across `MS-0028` (all 49 milestone issues total, with
every fix backed by permanent regression tests across both `Lsm` and `Column` storage):

- **Domain convergence through Round 17:**
  - **Domain 4 (Server & pgwire):** reached **0 confirmed P0, 0 confirmed P1** in Round 15 and
    remained untouched thereafter.
  - **Domain 2 (Transactions & Indexes):** reached **0 confirmed P0, 1 confirmed P1** in Round 17
    (the single P1 — 64-bit `RowId > u32::MAX` in `FtsHits.matched`/`within`/FTS pushdown/facets —
    is tracked as `ISS-xctj` under `MS-0029` alongside sidecar store unification `ISS-k7nq`).
  - **Domain 1 (Storage & Durability):** 2 localized `JsonShredded` P0s in Round 17 fixed in
    `ISS-0b2s` (tiled decoding/validation with `O(subcols)` pre-checks, `O(1)` tight-zone
    `Float64` finiteness validation; 0 P1s).
  - **Domain 3 (SQL & Semantics):** 3 P0s + 6 P1s in Round 17 all fixed in `ISS-h5e5` (parser
    chained `::type[]` bounds, empty `ARRAY[]` `lhs` preservation, `LIMIT`/`OFFSET` expression
    routing & pass-through/flattening guards, mixed `Int64`+`Decimal`/`Float64`/`Date`+`Timestamp`
    branch coercion + `JOIN ON`, vectorized agg ambiguity, correlated default types, `EXP`/`POWER`
    `NaN`/`Infinity`, and FTS `GROUP BY`/`HAVING` aliases).
- **2026-12-12 review reproducer verification (`docs/reviews/2026-12-12-claude/`, release `rizzdb-server` + live PostgreSQL 16):**
  - `unique_index_backfill.py`: PASS (0 duplicates across all variants)
  - `ddl_crash.py` (`drop` & `truncate`, 20 attempts × 20 indexes each): PASS (0 torn)
  - `iso_constraints.py` (`row` & `column`): PASS (34/34 scenarios each, 0 failed)
  - `txn_scaling.py`: PASS (linear; `n=8000`: `0.18 ms/update` vs PG 16 `0.23 ms/update`)
  - `server_liveness.py all`: PASS (`FAILED: none`)
  - `wire_fuzz.py all --iters 100`: PASS (`failures: none`, 0 panics)
  - `crash_bank.py` (`row` & `column`, 5 rounds each): PASS (0 problems)
  - `backup_probe.py` (`row`, 3 online backups): PASS (0 problems)
  - `index_fuzz.py --rounds 50`: PASS (`queries=3000 diffs=0` vs PG 16)
  - `storage_faults.py bitflip`: PASS (`silent/fatal: none`)
  - `sql_diff.py` (`semantics.sql` `row`/`column`, `txn.sql`, `audit2.sql`): PASS (0 P0/P1
    findings; remaining diffs are documented unsupported syntax/precision/display choices returning
    clean SQLSTATEs).
- **Zero-P0 gate status — NOT MET (waived by user decision after Round 17):** Round 17 still found
  2 P0s in Domain 1 (`ISS-0b2s`) and 3 P0s + 6 P1s in Domain 3 (`ISS-h5e5`). All Round 17 findings
  were fixed, but no final clean verification round completed with 0 confirmed P0s across all 4
  domains; per explicit user decision, `MS-0028` closes with this gate unmet to move directly into
  structural consolidation (`MS-0029`) before running a fresh post-consolidation 4-domain Red-Team
  verification milestone.

