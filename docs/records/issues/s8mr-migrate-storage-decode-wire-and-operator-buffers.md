---
id: IS-s8mr
title: "Migrate storage, decode, wire, and operator buffers to TrackedBuf and TrackedVec"
status: done
priority: P1
milestone: MS-0047
depends: [IS-xmnm]
created: 2026-12-24
adrs: [ADR-0113]
closed: 2026-12-25
---

# IS-s8mr — Migrate storage, decode, wire, and operator buffers to TrackedBuf and TrackedVec

## Goal

Migrate the primary `O(N)` buffer allocations across storage, decoding, query execution, and the
wire server to `AccountingBuf` / `TrackedBuf` / `TrackedVec` (`IS-xmnm`, `ADR-0113`), eliminating
manual capacity estimates and `Option<MemoryManager>` / `Option<MemorySlot>` bypasses:

1. **Storage & decode buffers (`rizzdb-lsm`, `rizzdb-log`, `rizzdb-store`):**
   - Route `BlockCache` block payloads, `BoundedDecodeSink` decompressed buffers, `read_blob`
     output buffers, `ReadOnlyOverlayVfs` copy-on-write buffers, and flush/compaction/bulk
     working buffers through `AccountingBuf` / `TrackedBuf` so exact `Vec::capacity()` is
     tracked automatically across growth, `shrink`, and `Drop`.
   - Remove `Option<MemoryManager>` / `Option<MemorySlot>` from production constructors
     (`BlockCache`, `RowCache`, `VfsBlobReader`, `ReadOnlyOverlayVfs`, `SegmentedIndexStore`),
     passing `MemoryManager::unlimited()` only in unit tests.
2. **Query execution & server buffers (`rizzdb-exec`, `rizzdb-server`):**
   - Migrate blocking operator backing arrays (`RunSorter`, hash join build/partition buffers,
     `SparseGroups` / aggregate state tables, `DISTINCT` / `UNION` spill buffers) to
     `TrackedVec` / `TrackedBuf` over `QueryAlloc`, cleanly handling fallible growth to trigger
     spill or `Error::MemoryBudgetExceeded`.
   - Migrate `pgwire` frame buffers and `COPY` staging buffers in `rizzdb-server` to
     `TrackedBuf` against `QueryMemoryPool` / `MemoryClass::Query`.
3. **Invariant:** Every migrated path accounts actual `capacity()` (including post-`clear()`
   retention) with zero drift on `Drop` and zero infallible-`push` abort paths.

## Behavior

- **Eliminate `Option<MemoryManager>` / `Option<MemorySlot>` bypasses in production constructors:**
  - `ReadOnlyOverlayVfs` (`crates/rizzdb-log/src/vfs.rs`): replaces `OverlayBuf { data: Vec<u8>, slot: Option<Arc<MemorySlot>> }` and manual `Drop`/`add`/`sub` with `AccountingBuf` (`AccountingAlloc::new(memory, class)`), requiring `(vfs, memory, class)` on `ReadOnlyOverlayVfs::new`.
  - `VfsBlobReader` and `read_blob_metered` (`crates/rizzdb-log/src/blob.rs`): remove `Option<Arc<MemoryManager>>` (require `Arc<MemoryManager>` on `VfsBlobReader::new` and `&Arc<MemoryManager>` on `read_blob_metered`), migrate the decoded output buffer `out` to `TrackedBuf` (`MemoryClass::Query`) via `try_with_capacity` + `try_resize` so exact backing capacity is accounted automatically on growth and drop, and require `memory` on `RunFiles::new` (`crates/rizzdb-lsm/src/files.rs`).
  - `BlockCache` (`crates/rizzdb-lsm/src/cache.rs`), `RowCache` (`crates/rizzdb-store/src/lsm/row_cache.rs`), `SegmentedIndexStore` (`crates/rizzdb-txn/src/seg_store/mod.rs`), and `BitmapSegmentStore` (`crates/rizzdb-txn/src/bitmap_segments.rs`): change `memory_slot: Option<MemorySlot>` to non-optional `MemorySlot` (passing `MemoryManager::unlimited()` only in unit tests).
  - `QueryMemoryPool` (`crates/rizzdb-query/src/budget.rs`): change `manager: Option<Arc<MemoryManager>>` to non-optional `Arc<MemoryManager>` (`QueryMemoryPool::new(limit)` delegates to `with_manager(limit, MemoryManager::unlimited())` for tests) and expose `shared_resources(&Arc<Self>) -> SharedResources` so `TrackedBuf` / `TrackedVec` can charge the shared pool + `MemoryClass::Query` directly.
- **Storage, decode, and operator buffers on `AccountingBuf` / `TrackedBuf` / `TrackedVec`:**
  - `Resources::tracked_resources(&self) -> SharedResources` (`crates/rizzdb-core/src/ctx.rs`, implemented by `QueryCtx` via `Arc::new_cyclic` `QueryCtxBudget` in `crates/rizzdb-exec/src/ctx.rs` and by `QueryMemoryPool` in `crates/rizzdb-query/src/budget.rs`) returns a `SharedResources` enforcing both local `QueryCtx::limit` / `QueryCtx::cancel()` and the statement's `QueryMemoryPool` with overflow-safe CAS accounting.
  - `BoundedAccountingByteSink` (`crates/rizzdb-lsm/src/decode_sink.rs`): adds an `AccountingBuf`-backed bounded decode sink so callers with a `MemoryManager` automatically track actual backing capacity alongside `MAX_DECOMPRESSED_BYTES` (stateless `Block::decode` continues to account decoded `Block` payloads via `BlockCache`'s required `MemorySlot`).
  - `RunSorter` (`crates/rizzdb-exec/src/spill.rs`): migrates `mem`, `TopNState::heap`, and `SortedRowIter::{InMemory, TopN}` to `TrackedVec` over `rc.tracked_resources()`, accounting actual backing vector capacity automatically alongside inner row payload bytes, including heap spine bytes in `ensure_headroom`, and spilling cleanly without untracked staging buffers or drop-then-re-reserve races.
  - Hash join `Groups<K>` and `KeyTable` (`crates/rizzdb-exec/src/join.rs`): migrates `start`, `rows`, `All`, `Dense::rows`, and temporary build buffers (`group`, `counts`, `fill`) to `TrackedVec` over `env.rc.tracked_resources()`, falling back from optional `KeyTable::dense` to `KeyTable::I64` on budget refusal and triggering Grace hash join spill from `Build::try_new` on `MemoryBudgetExceeded`.
  - `GroupTable` (`crates/rizzdb-exec/src/kernels.rs`, shared by `Aggregator` and vectorized group kernels): migrates `slots` and `hashes` to `TrackedVec<u64>` with fallible `try_insert`, cleanly signaling spill or `MemoryBudgetExceeded` via `Meter::record_refusal` and truncating uncommitted key columns in `Aggregator::new_group`.
  - `DISTINCT` / `UNION` spill transition (`crates/rizzdb-exec/src/{select.rs,set_op.rs,spill.rs}`): eliminates the unbounded `buffered_rows: Vec<Vec<Value>>` staging allocation altogether by streaming remaining rows directly from `Option<(&ResultBatch, usize)>` into `SpilledDistinctIter::new`.
  - `pgwire` `WireFrame` and `COPY` `CopyRecordParser` (`crates/rizzdb-server/src/{wire.rs,copy.rs,protocol/conn.rs,protocol/extended.rs}`): replaces `WireFrame::body: Vec<u8> + Option<MemoryReservation>` and `CopyRecordParser::{buf, scratch, buf_reservation, scratch_reservation}` with `TrackedBuf` backed by `pool.shared_resources()`, capping incremental wire growth at `total_len` via `try_reserve_exact`, dropping `body_buf` in `handle_bind` before reserving portal params, and tracking exact retained capacity across `clear()`/`reconcile_memory()`/`Drop` with zero manual reservations.

## Tests

- Unit tests in `crates/rizzdb-log/src/{vfs.rs,blob.rs}` and `crates/rizzdb-lsm/src/decode_sink.rs` verifying `OverlayBuf` (`AccountingBuf`), `read_blob_metered` (`TrackedBuf`), and `BoundedAccountingByteSink` track exact backing capacity and release to `0` on drop / error.
- Unit tests in `crates/rizzdb-exec/src/kernels.rs` and `crates/rizzdb-server/src/copy.rs` verifying `GroupTable` (`TrackedVec<u64>`) and `CopyRecordParser` (`TrackedBuf`) enforce tight budgets without aborts, track retained capacity across `reconcile_memory()`, and release to `0` on `clear()`/`Drop`.
- Independent fresh-agent adversarial review (`IS-s8mr Migration Reviewer`) catching 5 edge cases (`KeyTable::dense` fallback, wire `2x` growth overshoot, `Aggregator::new_group` mid-batch key truncation, `QueryCtx`/`QueryMemoryPool` `tracked_resources()` uniformity, and `RunSorter::finish` Top-N staging/headroom) — all fixed and verified.
- Full `scripts/check-closeout.py --pre-push` across the workspace.

## Outcome

- Eliminated all `Option<MemoryManager>` / `Option<MemorySlot>` bypasses in production constructors across `ReadOnlyOverlayVfs`, `VfsBlobReader` / `read_blob_metered`, `RunFiles`, `BlockCache`, `RowCache`, `SegmentedIndexStore` / `BitmapSegmentStore`, and `QueryMemoryPool`.
- Migrated storage, decode, operator, and wire buffers to `AccountingBuf`, `TrackedBuf`, and `TrackedVec` (`ReadOnlyOverlayVfs`, `read_blob_metered`, `BoundedAccountingByteSink`, `RunSorter` / `TopNState` / `SortedRowIter`, join `Groups` / `KeyTable`, `GroupTable` / `Aggregator`, `pgwire` `WireFrame`, and `COPY` `CopyRecordParser`) and eliminated the `DISTINCT`/`UNION` spill staging `Vec<Vec<Value>>`.
- Unified `Resources::tracked_resources()` across `QueryCtx` (`QueryCtxBudget`) and `QueryMemoryPool` via `Arc::new_cyclic` weak self-references with overflow-safe CAS accounting.
- Addressed all 5 concrete findings from an independent adversarial review (`KeyTable::dense` fallback, incremental wire `2x` overshoot cap, `Aggregator::new_group` key truncation on refusal, `QueryCtx`/`QueryMemoryPool` `tracked_resources()` uniformity, and zero-staging `SortedRowIter::TopN` + `ensure_headroom` spine accounting).
- Verified with `scripts/check-closeout.py --pre-push`: all 21/21 steps passed (1807/1807 workspace CI tests, loom/shuttle checks, clippy, rustdoc, bench-smoke).


