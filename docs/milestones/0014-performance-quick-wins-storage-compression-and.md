---
id: MS-0014
title: "Performance quick wins, storage compression and footprint"
status: planned
created: 2026-12-07
---

# MS-0014 — Performance quick wins, storage compression and footprint

## Goal

Close the highest-ROI performance and disk-footprint gaps measured in the 2026-12-07 multi-domain
audit ([perf-audit-2026-12.md](../experiments/perf-audit-2026-12.md)) and MS-0008 carry-overs:

- **3–5× smaller on-disk footprint** across column-primary, row-primary, and ordered-index runs via
  FSST string compression + RLE (`ISS-0135`) and LZ4/Zstd block + key-prefix compression (`ISS-0136`).
- **PostgreSQL-parity composite index pagination & serving:** per-column `DESC` ordering in ordered
  indexes for mixed-direction `ORDER BY ... LIMIT` pushdown (`ISS-0134`, closing the 3.7×
  `catalog_filter` gap), `MIN`/`MAX` from index ends and zone maps (`ISS-0074`, closing the
  5–280× gap), `IN` on ordered indexes (`ISS-0097`), and pgwire `IN`-list overhead (`ISS-0138`).
- **SQL & scan quick wins:** `ORDER BY` aggregate expressions (`ISS-0137`), CTE outer-filter
  pushdown (`ISS-0121`), coalesced cold column reads (`ISS-0083`), row-primary key-range reads
  (`ISS-0113`), and updated row-table cost constants (`ISS-0103`).

## Exit criteria

| # | Criterion | Target | Baseline (`3c0f4b5`, 2026-12-07) |
| --- | --- | --- | --- |
| E1 | Mixed-direction `ORDER BY ... LIMIT` pushdown on ordered indexes (`ISS-0134`) | `catalog_filter` p50 ≤ `0.50 ms` over pgwire (PostgreSQL 16 parity) with `IndexKeep` pushdown | `1.38–1.46 ms` (PG 16: `0.38 ms`) |
| E2 | Column-primary storage compression (`ISS-0135`) | 1M OLAP dataset column-primary disk size ≤ `140 MiB` (≤ DuckDB `138 MiB`) with warm scan parity | `283.9 MiB` (DuckDB `138.0 MiB`, ClickHouse `88.3 MiB`) |
| E3 | Row-primary & index run compression (`ISS-0136`) | 1M OLAP row-primary disk size ≤ `160 MiB` (≥ 2.4× reduction) with warm point-read parity | `381.7 MiB` (OLTP Probe B row `36.7 MiB` vs MySQL `16.1 MiB`) |
| E4 | Index/planner/SQL quick wins (`ISS-0074`, `ISS-0097`, `ISS-0137`, `ISS-0138`, `ISS-0121`, `ISS-0083`, `ISS-0103`, `ISS-0113`) | `MIN`/`MAX` on indexed column `< 0.5 ms` on both storages; `ORDER BY SUM(x)` parses & matches DuckDB/SQLite; `IN (50)` pgwire `< 1.0 ms`; all planned quick wins closed with before/after measurements | `MIN`/`MAX` `4.05` / `208.8 ms`; `ORDER BY SUM(x)` parse error; `IN (50)` `2.14 ms` |
| E5 | Full correctness & closeout gates | `scripts/check-closeout.py` passes (incl. `lsm-tiny`, `storage-column`, loom, release differentials) | Baseline green |

## Protocol

- Each issue measures its targeted workloads before and after on the local release build (plus an
  out-of-benchmark generalization case per [process, "Measurements"](../development-process.md#measurements))
  and records exact figures in its `## Outcome`.
- All format changes (per-column `DESC` index metadata, FSST/RLE column chunks, compressed/prefix-coded
  run blocks) keep full CRC-32C validation, deterministic crash-loop verification, and SQLite/model
  differential equivalence across `Reference`, `Lsm`, and `Column` storage.
- GCP `c3-standard-4-lssd` measurement is reserved for milestone closeout (or when a disk/sync/cold-I/O
  trade-off requires hardware confirmation).

## Scope

In: `ISS-0134`, `ISS-0135`, `ISS-0136`, `ISS-0074`, `ISS-0083`, `ISS-0097`, `ISS-0103`, `ISS-0137`,
`ISS-0138`, `ISS-0113`, `ISS-0121`. Out: FTS/Block-Max WAND (`MS-0015`), OTel rollups/delta2
(`MS-0016`), multi-core morsel execution & 3-way pipelined joins (`MS-0010`).
