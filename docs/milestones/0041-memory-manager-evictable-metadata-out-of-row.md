---
id: MS-0041
title: "Memory manager, evictable metadata, out-of-row values, operator spill"
status: done
created: 2026-12-15
closed: 2026-12-19
---

# MS-0041 — Memory manager, evictable metadata, out-of-row values, operator spill

## Goal

Make the envelope's first line true ([target architecture](../target-architecture.md) sections 1 and 6): no architectural ceiling on
data relative to RAM, verified on data 10× the memory budget. Operator spill plugs in behind
the memory-reservation interface of ADR-0080.

- One memory manager with fixed shares (`ISS-gb38`); evictable run metadata (`ISS-eb22`).
- Out-of-row large values (`ISS-ysfa`).
- Spill in sort, aggregate, distinct and hash join (`ISS-49xd`).
- Consolidate primary keys onto ordered unique indexes (`ISS-mbzj`), then move the LSM authority out of `rizzdb-txn` with the reference store test-only (`ISS-bxvb`).
- Larger-than-memory nightly oracle (`ISS-25bb`).

## Exit criteria

1. All seven issues `done`.
2. The larger-than-memory oracle passes nightly: data at least 10× the memory budget, no crash,
   peak resident size within a fixed multiple of the budget.
3. A sort, an aggregate and a join whose state exceeds the query budget complete by spilling.
4. Zero functional and performance regressions on data that fits in memory.

## Protocol

Criterion 2 records data size, budget and peak resident size per run. Performance: the four benchmark suites of `MS-0032` (`oltp-embedded`, `fts-probe`, `eshop-analytics`, `rizzdb-sqlbench`), same host, builds alternated, median per benchmark, a regression is more than 10% slower.

## Scope

In: memory accounting across `rizzdb-lsm`, `rizzdb-txn`, `rizzdb-index` and the execution
crate; value storage; operator spill. Out: parallel execution (`MS-0010`; `ISS-0019`'s spill is
covered by `ISS-49xd`).

## Outcome

Baseline commit: `040bf83`. Final closeout commit: `9a4decf` (push CI `50459194331`, `Deploy demo` `50459451317`, `Records` `50459194354`, and hosted `nightly.yml` run `50459217041` — all 12/12 jobs green: `build-artifacts`, `macos-smoke`, `differentials`, `fuzz-smoke`, `ltm-oracle`, `blackbox`, `pg-drivers`, `orm-compat`, `pg-compat`, `lsm-tiny`, `storage-column`, `full`).

1. **All issues `done` — MET.** All 7 planned issues (`ISS-gb38`, `ISS-eb22`, `ISS-49xd`, `ISS-ysfa`, `ISS-mbzj`, `ISS-bxvb`, `ISS-25bb`) and 4 closeout-gate issues filed under `MS-0041` (`ISS-tfnm`, `ISS-myfz`, `ISS-3mvv`, `ISS-jxpv`) — 11/11 total — are `done`, with ADRs `ADR-0088`, `ADR-0089`, `ADR-0090`, `ADR-0091` accepted and `ADR-0014`, `ADR-0024`, `ADR-0029`, `ADR-0041`, `ADR-0053`, `ADR-0059`, `ADR-0080` amended.
2. **Larger-than-memory oracle passes nightly (`>= 10x` budget, no crash, bounded peak RSS) — MET.** Hosted `nightly.yml` run `50459217041` (`ltm-oracle` job `155694667316`, `rizzdb-memory ltm-oracle --budget-mib 64 --data-mib 2048 --max-rss-multiple 2.5`) passed in `20.0 s` with `0` failures and `0` reopen index rebuilds:
   - **Budget:** `64.0 MiB` (`67,108,864 B`, query share `8.0 MiB`).
   - **Data size:** `2,059.75 MiB` logical (`2,159,804,181 B` = **`32.18x` budget**; `1,914.39 MiB` on disk across `1,376.2 MB` runs, `608.2 MB` `.blb` blobs, and `16.6 MB` `.seg` indexes; `473,710` items + `1,835,457` orders across row-primary LSM, column-primary LSM, ordered, bitmap/facet, JSON bitmap, and FTS indexes).
   - **Peak resident size:** `80.88 MiB` (`84,811,776 B` = **`1.26x` budget**, cap `2.5x`); peak live heap `34.67 MiB` (`36,357,683 B`), `12,790` cache evictions, `329,624 B` resident metadata (`294,381` hits / `801` misses).
3. **Sort, aggregate, and join exceeding the query budget complete by spilling — MET.** Verified both in dedicated SQL spill tests (`crates/rizzdb-query/tests/fast/sql/spill.rs`, 313/313 release differentials, and 800/800 `rizzdb-bench::resource` cases including `WideRows` 96 × 1 MiB rows under an 8 MiB pool / 48 MiB heap cap) and in hosted `ltm-oracle` run `50459217041` (`8 MiB` query share):
   - `ORDER BY` sort: `35,737,221 B` (`34.08 MiB`) across `6` spill files (`79,891` rows, `226 ms`).
   - `GROUP BY` aggregate: `11,568,140 B` (`11.03 MiB`) across `32` spill files (`524,288` rows, `464 ms`).
   - `SELECT DISTINCT`: `35,248,076 B` (`33.62 MiB`) across `32` spill files (`79,891` rows, `284 ms`).
   - `HashJoin` (Grace hash join): `44,781,491 B` (`42.71 MiB`) across `64` spill files (`36,965` rows, `932 ms`).
4. **Zero functional and performance regressions on data that fits in memory — MET.**
   - Functional: all 12 hosted `nightly.yml` jobs green on `9a4decf` (`full`, `differentials`, `storage-column`, `lsm-tiny`, `pg-compat`, `pg-drivers`, `orm-compat`, `blackbox`, `fuzz-smoke`, `macos-smoke`), plus zero plan changes and zero row-digest changes across all 37 `bench-smoke` metrics vs baseline `040bf83`.
   - Performance: 5-round interleaved release A/B (`scripts/bench-smoke.py`, baseline `040bf83` vs `41ef005`, with 5-round A/A noise calibration) showed zero regressions > 10% across all four suites (`oltp-embedded`: `+1.0%` to `+7.3%`; `eshop-analytics`: `-1.6%` to `-6.6%` faster; `dml/*`: `-3.4%` to `+3.7%`; `fts-probe`: `-7.0%` to `+9.0%`; `rizzdb-sqlbench`: `sql_join_pk_lookup` `-0.4%`, `sql_olap_group_by` `+1.5%`, `sql_join_group` `+0.3%`, `sql_json_agg` `+2.0%`, `sql_json_attr_filter` `-0.9%`, `sql_fts_bm25_top20` `+0.7%`, `sql_ix_in_rows` `+4.3%`, `sql_pk_range_5000_rows` `+6.0%`). Sub-ms PK queries were verified instruction-exact via `--callgrind`: `sql_pk_point` `-0.2%` (`29,663.8 -> 29,610.8` Ir), `sql_pk_in_50` `+1.1%`, `sql_pk_range_100` `+2.6%`. Subsequent commits (`1d23699`, `ef4d18d`, `026b406`, `9a4decf`) touched only spill/wide-row paths, `gc_blobs` fast-path/try-lock, `Stall::IndexDelta` error backoff, and tests.

## Retrospective

- **What went well:** Plugging operator spill behind `ADR-0080`'s `Reservation::try_grow` and unifying memory shares in `MemoryManager` (`ADR-0088`) brought peak RSS on 2 GiB of multi-index data under a 64 MiB budget down to `1.26x` (`80.88 MiB`) while preserving in-memory fast paths. Extracting `rizzdb-store` (`ADR-0091`) and consolidating primary keys onto ordered unique indexes (`ADR-0090`) removed major duplication across storage and index paths.
- **What caused friction:** Five hosted `nightly.yml` closeout round-trips were needed because `[profile.ci]` skips slow/resource/storage-column/lsm-tiny suites, `nightly.yml` uses `fail-fast` (hiding downstream failures behind the first failure), and 16 nightly-only slow tests hardcoded raw `IndexId::ZERO`/`IndexId::new(1)` literals. Running local `--no-fail-fast` sweeps across slow, `RIZZDB_STORAGE=column`, and `RIZZDB_LSM_TINY=1` immediately caught all remaining issues, including two real P0 defects (`gc_blobs` vs `checkpoint` manifest-lock deadlock and `WideRows` spill buffer retention).

