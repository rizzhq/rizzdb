---
id: IS-qzbw
title: "Add calibrated memory-tracked wrappers for roaring bitmaps and rustls connections"
status: planned
priority: P1
milestone: MS-0047
depends: [IS-xmnm]
created: 2026-12-24
adrs: [ADR-0113]
---

# IS-qzbw — Add calibrated memory-tracked wrappers for roaring bitmaps and rustls connections

## Goal

Account for the two remaining third-party allocating dependencies in the engine and server
(`roaring` and `rustls`) through calibrated RAII wrappers without forking upstream crates
(`ADR-0113`):

1. **`roaring` (`TrackedRoaring` in `rizzdb-index`):**
   - Keep `roaring` as an upstream dependency (do not fork solely for memory accounting).
   - Wrap resident `RoaringBitmap` values held in bitmap/JSON-bitmap/FTS index deltas, posting
     lists, and caches with a `MemoryGuard` / `MemorySlot` updated from a container-aware heap
     estimator (`statistics()` backing sizes plus `CountingAlloc`-calibrated per-container
     `Container` + `Vec` slack overhead across sparse-array, run, and dense-bitmap shapes,
     avoiding the 5–10x `serialized_size()` undercount on sparse containers), and
     header-validate/pre-reserve worst-case heap size in `validate_and_deserialize_roaring`
     before allocating.
2. **`rustls` (`TrackedTlsConn` in `rizzdb-server`):**
   - Keep `rustls` / `ring` untouched for cryptographic security and upstream CVE updates.
   - Measure the real per-connection heap footprint (`(live(400) - live(100)) / 300`) under
     `CountingAlloc` and charge a per-connection `MemoryGuard` (released on connection drop) so
     concurrent TLS connections stay accounted within the engine budget.
3. **Calibration tests:** add `CountingAlloc` calibration tests in `rizzdb-bench` verifying that
   both wrappers track actual live heap within `[0.80x, 1.35x]` across sparse-array, run, and
   dense-bitmap roaring shapes and across TLS connections.
