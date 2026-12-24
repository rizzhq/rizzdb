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
     lists, and caches with a `MemoryGuard` / `MemorySlot` updated from
     `serialized_size()` plus a `CountingAlloc`-calibrated per-container overhead factor
     (`~1.15x`), and pre-reserve the input slice size in `validate_and_deserialize_roaring`
     before allocating.
2. **`rustls` (`TrackedTlsConn` in `rizzdb-server`):**
   - Keep `rustls` / `ring` untouched for cryptographic security and upstream CVE updates.
   - Measure the real per-connection heap footprint (`(live(400) - live(100)) / 300`) under
     `CountingAlloc` and charge a per-connection `MemoryGuard` (released on connection drop) so
     concurrent TLS connections stay accounted within the engine budget.
3. **Calibration tests:** add `CountingAlloc` calibration tests in `rizzdb-bench` verifying that
   both wrappers track actual heap within tight bounds across upstream crate upgrades.
