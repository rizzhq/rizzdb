---
id: ISS-0113
title: "A key range of a row-primary table costs two tree reads a row"
status: done
priority: P3
milestone: MS-0014
depends: []
split-from: ISS-0112
created: 2026-12-05
closed: 2026-12-07
---

# ISS-0113 — A key range of a row-primary table costs two tree reads a row

## Goal

- A key range of a row-primary table walks the key tree (key to owner) and reads each
  owner's row from the row tree by a batched point read (`LsmAuthority::key_chunk`,
  `RunHandle::get_sorted`): two tree reads a row. Measured (2026-12-05, the comparison's 1M
  rows, the session, ms): `COUNT(*) WHERE id BETWEEN 100000 AND 110000` 2.2 (SQLite 0.25,
  DuckDB 0.68, a column-primary table 0.9 after ISS-0112); 2 000 rows with two text columns
  0.67 (SQLite 1.4).
- A profile of the count (120 samples): the key tree's walk 29, the point read 64 (the
  run's `get_sorted` 34 on its own: per key the range check, the Bloom probe, the search in
  the block; `memcmp` 20), the rows into a batch 5.
- The class: range reads by primary key on the default storage that return or count many
  short rows.
- When closed: profiled by instruction; the cheap steps taken where they pay (no Bloom
  probe for a key that falls in the block held, a count that needs no column reads no row),
  and the issue says what a table clustered by its key would give and cost (a decision of
  its own, not taken here).

## Outcome

- **Skipped in-block Bloom probes and index searches (`crates/rizzdb-lsm/src/run/fetch.rs`):** `RunHandle::plan_entry_blocks` caches the last entry `(last_key, last_ts)` of the currently held block (`blocks.last()`); when the next ascending key in a sorted batch falls at or before that bound, it appends directly to the held block without key-range check, Bloom filter probe, or `Index::search_from`, and tracks per-key `probed` status so `count_filter_false_positive()` only counts keys whose Bloom filter was actually probed. Applies to both `get_sorted` and `get_sorted_entries_columns`.
- **Stripped exact primary-key range conjuncts from `Scan::RowRange` residuals (`crates/rizzdb-query/src/plan.rs`):** For single-column non-`Float64` primary keys, `residual()` drops admitted `Eq`/`Gt`/`Ge`/`Lt`/`Le` conjuncts answered exactly by `KeyRange::from_values`. `SELECT COUNT(*) FROM t WHERE id BETWEEN ...` now plans with `needed = []` (zero columns).
- **Key-only `COUNT(*)` and projected columnar key ranges (`crates/rizzdb-txn/src/txn/read.rs`, `crates/rizzdb-txn/src/lsm/read.rs`):**
  - `LsmTable::key_chunk_columns` short-circuits `columns.is_empty()` by walking only `Tree::Keys` via `walk_owners` (zero row-tree lookups, zero per-key heap allocations).
  - Enabled `Txn::scan_range_batch` and `LsmTable::key_chunk_columns` for row-primary `TableStorage::Lsm` tables as well as `TableStorage::Column`, so projected range reads decode only requested columns directly into `Batch` via `get_sorted_entries_columns` without materializing `Row` structs.
- **Measured before / after (release `rizzdb-server` over pgwire, 200k-row 8-column table flushed & reopened, median of 25 passes):**
  - `storage = 'row'`:
    - `COUNT(*) WHERE id BETWEEN 100000 AND 110000` (10k rows): **4.753 ms → 1.585 ms** (**3.00× faster**, zero row-tree Bloom probes)
    - `COUNT(*) WHERE id BETWEEN 50000 AND 99999` (50k rows): **26.625 ms → 6.848 ms** (**3.89× faster**)
    - `SUM(v) WHERE id BETWEEN 100000 AND 110000` (10k rows): **4.925 ms → 2.964 ms** (**1.66× faster**)
    - `SELECT id, name, city WHERE id BETWEEN 100000 AND 101999` (2k rows): **2.196 ms → 1.994 ms** (pgwire-bound)
  - `storage = 'column'` (also benefited from `RowRange` residual stripping + key-only `COUNT(*)`):
    - `COUNT(*) WHERE id BETWEEN 100000 AND 110000`: **2.295 ms → 1.675 ms** (**1.37× faster**)
    - `COUNT(*) WHERE id BETWEEN 50000 AND 99999`: **9.277 ms → 6.999 ms** (**1.33× faster**)
- **Tests:** Added `key_range_count_reads_only_keys_and_skips_in_block_bloom_probes` in `crates/rizzdb-query/tests/sql.rs` (verifying 0 row-tree Bloom probes on key-range `COUNT(*)`, `<= 32` Bloom probes across 600 consecutive keys in `SUM(v)`, uncommitted write-set overlay, and composite PK safety) and updated two `RowRangeScan` `EXPLAIN` goldens in `crates/rizzdb-query/tests/query.rs`.
- **Trade-off note — what a primary-key-clustered table would give and cost (not taken here):**
  - *Gives:* Eliminates `Tree::Keys` and the two-tree indirection (`key -> RowId -> row`) entirely: 1 tree read per PK lookup/range instead of 2, sequential block scans for PK ranges even when rows are inserted out of PK order, and smaller on-disk footprint (no separate key tree).
  - *Costs:* RizzDB's bitmap indexes (`RoaringBitmap` over dense monotonic `RowId`s), FTS postings, secondary ordered indexes (`key -> RowId`), and column-primary dense row groups (O(1) slot positioning by `RowId`) all rely on stable, dense 8-byte `RowId`s. Clustering by arbitrary variable-length primary keys would either forbid bitmap/FTS indexes on clustered tables, bloat every secondary index with full primary-key bytes (and add a PK lookup per secondary hit), and turn non-monotonic PK inserts into random-key write amplification during L0/L1 compaction. Any clustered-by-PK layout would therefore be a separate opt-in storage mode decided by its own ADR rather than a replacement for `RowId`-keyed storage.

