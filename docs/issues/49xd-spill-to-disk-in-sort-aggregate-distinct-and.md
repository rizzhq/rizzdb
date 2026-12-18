---
id: ISS-49xd
title: "Spill to disk in sort, aggregate, distinct and hash join"
status: done
priority: P1
milestone: MS-0041
depends: [ISS-gb38]
created: 2026-12-15
adrs: [ADR-0080]
closed: 2026-12-18
---

# ISS-49xd — Spill to disk in sort, aggregate, distinct and hash join

## Goal

Blocking operators fail at the memory budget. Implement spill behind the memory-reservation interface so a query larger than its budget completes.

## Behavior

- **Non-latching soft reservation (`ADR-0080`):** `Reservation::try_grow(bytes) -> Result<bool>` (and `QueryCtx::try_reserve` delegating to `Statement::try_reserve`) attempts a memory reservation without latching `MemoryBudgetExceeded` on the statement, allowing blocking operators to spill on refusal while preserving immediate error propagation on cancellation or unspillable single-item overflow.
- **VFS-backed query spill files (`ADR-0011`, `ADR-0080`):** `Txn::create_spill_file` / `Storage::create_spill_file` allocate private `query-spill-<16hex>-<8hex>.tmp` files on the engine's `Vfs`. Rows are written in CRC-32C-checked framed chunks using `rizzdb_log::codec::{put_row, get_row}` and streamed back one chunk at a time. `Drop for SpillFile` deletes the file automatically on completion, early `LIMIT` stop, cancellation, or error; recovery (`is_query_spill_name`) sweeps any leftover files after a crash. `profile::Counter::{SpillBytes, SpillFiles}` record spill activity.
- **In-memory fast path preserved:** Every operator runs its existing in-memory path with zero extra I/O whenever its state fits within the query budget.
- **External merge sort (`ORDER BY`):** When `Sorted` (and `SELECT ... ORDER BY ... FOR UPDATE/SHARE`) hits `try_grow == false` with buffered rows, it sorts and flushes runs to `SpillFile`s, releases memory, performs bounded fan-in multi-pass K-way stable merges when runs exceed `MAX_MERGE_FANIN`, and streams final sorted batches.
- **Spilling `DISTINCT` (`SELECT DISTINCT`, `UNION`):** When `seen` hits `try_grow == false`, previously emitted keys and remaining candidate rows are hash-partitioned into `P` spill files (`SqlSetKey` canonical hashing). Partitions are processed lazily one at a time (recursively re-partitioning with a new seed on overflow, falling back to external sort-distinct at max depth).
- **Spilling `HashAggregate` (`GROUP BY` and `DISTINCT` aggregates):** `Aggregate::fold` returns a streaming batch iterator. The columnar `fold_kernel` runs with a spillable `Meter` (never latching `MemoryBudgetExceeded`) and falls back to spilling `fold_rows` on budget hit. When `fold_rows` hits `try_grow == false`, accumulated partial `AggState`s and remaining input rows are hash-partitioned across `P` spill files and finalized partition-by-partition (recursively re-partitioning on overflow; external sort-deduplication fallback for huge ungrouped or single-group `DISTINCT` aggregates).
- **Spilling Grace hash join (`INNER`, `LEFT`, `SEMI`, `ANTI`):** When a join step's build side (or `DriveLeft` buffer) exceeds the query budget on `try_grow`, build and probe inputs are hash-partitioned across `P` spill files (handling `NULL` keys per SQL join semantics) and probed partition-by-partition via the existing `Build`/`probe_chunk`/`residual`/`after` path. Oversized partitions recursively re-partition up to max depth and fall back to chunked block-nested-loop (with per-probe matched tracking for `LEFT`/`SEMI`/`ANTI`) for skewed single-key or cross-join partitions. Multi-way joins compose cleanly by streaming step outputs.

## Tests

- Unit tests in `rizzdb-core` (`Reservation::try_grow` / `clear`), `rizzdb-log` (`is_query_spill_name` recovery sweep), and `rizzdb-txn` (`SpillFile` chunked roundtrip, CRC corruption check, drop cleanup).
- Integration & differential tests in `rizzdb-exec` and `rizzdb-query` comparing tight-budget spilling runs against unlimited in-memory results for:
  - External merge sort (multi-key, `ASC`/`DESC`, `NULLS FIRST`/`LAST`, stability, multi-pass merge, `LIMIT`/`OFFSET`);
  - Spilling `SELECT DISTINCT` and `UNION` (including skewed keys and early `LIMIT` drop);
  - Spilling `HashAggregate` (`COUNT`, `SUM`, `AVG`, `MIN`, `MAX`, `COUNT/SUM/AVG(DISTINCT)`, `STRING_AGG`, ungrouped `COUNT(DISTINCT)`, high-cardinality streaming output exceeding budget);
  - Spilling Grace hash join (`INNER`, `LEFT`, `SEMI`, `ANTI`, multi-key, `NULL` keys, residual `ON`, skewed single-key build side, 3-way join);
  - Verification that `Counter::SpillBytes > 0`, `QueryMemoryPool::used() == 0`, zero leftover `query-spill-*.tmp` files on normal finish, `LIMIT`, and cancel, and crash-recovery cleanup of orphaned `query-spill-*.tmp` files.

## Outcome

- Added non-latching `Reservation::try_grow` / `Reservation::clear` and scan-batch headroom tracking (`Resources::observe_scan_batch` / `scan_batch_headroom`) in `rizzdb-core` + `QueryCtx` (`ADR-0080` amended), plus `profile::Counter::{SpillBytes, SpillFiles}`.
- Added VFS-backed, CRC-32C-checked chunked `SpillFile` / `SpillReader` / `OwnedSpillReader` (`query-spill-<16hex>-<8hex>.tmp`) in `rizzdb-txn`, exposed via `Storage::create_spill_file` (forwarded by `CatalogStorage`), with automatic drop deletion and quiet-reopen + recovery orphan sweeping (`is_query_spill_name`, `Checkpointer::remove_spill_leftovers`).
- Implemented external merge sort (`RunSorter` / `SortedRowIter` / bounded fan-in K-way merge), recursive hash-partitioned `DISTINCT` / `UNION` (`SpilledDistinctIter` with sort-distinct fallback), streaming + recursive hash-partitioned `HashAggregate` (`SpilledAggregateIter` + sequential `SortedAggIter` for ungrouped/skewed `DISTINCT` aggregates), and Grace / recursive hash-partitioned `HashJoin` (`GraceJoinStep` + `ChunkedBnlPart` with packed matched bitset for skewed single-key and cross-join partitions), keeping in-memory fast paths untouched when state fits within the query budget and proactively flushing when remaining budget approaches scan-batch headroom (including `Dict`-to-`Text` expansion).
- Updated `docs/architecture.md` and `adversarial_sql` `mem_bomb` to cover spilling cross-join sorts; added 10 focused spill integration tests in `crates/rizzdb-query/tests/fast/sql/spill.rs` and unit tests in `rizzdb-core` and `rizzdb-txn`.
- Verified: 313/313 release differentials (`scripts/check-closeout.py --differentials`) and full `scripts/check-closeout.py --pre-push` green.


