---
id: IS-s8mr
title: "Migrate storage, decode, wire, and operator buffers to TrackedBuf and TrackedVec"
status: planned
priority: P1
milestone: MS-0047
depends: [IS-xmnm]
created: 2026-12-24
adrs: [ADR-0113]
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
