---
id: ISS-0110
title: "A grouped aggregate over a text key of a row-primary table takes twice the table's scan"
status: done
priority: P3
milestone: MS-0008
depends: []
split-from: ISS-0109
created: 2026-12-05
closed: 2026-12-06
---

# ISS-0110 — A grouped aggregate over a text key of a row-primary table takes twice the table's scan

## Goal

- `SELECT tag, COUNT(*) FROM facts GROUP BY tag` (1000 texts) over 1M rows of a row-primary
  table takes 737 ms and `GROUP BY grp, status` with `MIN` and `MAX` 750 ms, where the
  table's scan with a sum of one column takes about 340 ms (the session, 2026-12-05, after
  ISS-0102 and ISS-0109); the column-primary table takes 34 ms and 33 ms, SQLite 446 ms.
  Not profiled: a row-primary scan gives a text column as one string per row (no
  dictionary), so every row's key is allocated, hashed and compared as a string.
- The class: `GROUP BY`, `DISTINCT` and joins on a text column of a row-primary table.
- When closed: the statement is profiled; then the scan's text values of a block are shared
  or coded (a dictionary per batch) if that is the cost, or the issue records what is.

## Outcome

- Added bounded per-column dictionary encoding (`MAX_ROW_SCAN_DICT = 2048`) to row-primary
  scans in `LsmColumnScan` (`crates/rizzdb-lsm/src/colscan.rs`) backed by `Dict::code_of_str`
  and a shared O(1) open-addressing hash lookup table (`Dict::build_lookup` / `Dict::with_lookup`
  in `crates/rizzdb-core/src/batch.rs`).
- Low- and medium-cardinality text columns promote their sorted dictionary (`Arc<[Arc<str>]>`)
  plus lookup table across chunks so subsequent chunks allocate zero `Arc<str>` strings and
  downstream `GROUP BY` / `DISTINCT` operators hit their `ColumnVec::Dict` (`Arc::ptr_eq`)
  fast paths; high-cardinality columns spill back to `ColumnVec::Text` once and disable
  dictionary building for the rest of the scan.
- Measured on 1M-row `facts` (`/dev/shm`, 2-vCPU VM, `rizzdb-row`, together with ISS-0107):
  - `group by 5 texts`: **560 → 307 ms** (1.82x)
  - `group by 1000 texts`: **569 → 326 ms** (1.75x)
  - `group by two keys` (`grp, status`): **592 → 332 ms** (1.78x)

