---
id: IS-qzbw
title: "Add calibrated memory-tracked wrappers for roaring bitmaps and rustls connections"
status: done
priority: P1
milestone: MS-0047
depends: [IS-xmnm]
created: 2026-12-24
adrs: [ADR-0113]
closed: 2026-12-25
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
3. **Calibration tests:** add `CountingAlloc` calibration tests verifying that both wrappers track
   actual live heap within `[0.80x, 1.35x]` across sparse-array, run, and dense-bitmap roaring
   shapes and across TLS connections.

## Behavior

- **`crates/rizzdb-index/src/tracked_roaring.rs` (`TrackedRoaring` + `roaring_heap_bytes` +
  `validate_and_deserialize_roaring_metered`):**
  - `roaring_heap_bytes` estimates live heap directly from `RoaringBitmap::statistics()`, correcting
    for `roaring 0.10.12`'s `n_bytes_array_containers` 2x bug (`array.capacity() * size_of::<u32>()`
    on a `Vec<u16>` store -> `/ 2`), adding exact `8192 B` per bitset container, and a calibrated
    `1.25x` midpoint factor on `Vec<Container>` (`32 B/slot`) to cover both exact deserialized
    vectors and power-of-two incrementally grown vectors.
  - `validate_roaring_and_estimate_heap` validates portable Roaring headers/offsets/runs and
    computes the decoded heap size (including decoding portable run containers into `Array` when
    `card <= 4096` or `Bitmap` `8192 B` when `card > 4096`), rejecting over-budget bitmaps and
    run-container decompression bombs **before** calling `RoaringBitmap::deserialize_from`.
  - `TrackedRoaring` wraps `RoaringBitmap` + `MemoryGuard` with rollback-on-OOM `try_insert`,
    `try_insert_range`, `remove`, `clear`, and 100% release on `Drop`.
  - `PBitmap::heap_bytes()` and `Candidates::heap_bytes()` delegate to `roaring_heap_bytes`, and
    `segment/fulltext/mod.rs::decode_candidates` now routes through
    `validate_and_deserialize_roaring`.
- **`crates/rizzdb-server/src/wire.rs` (`TrackedTlsConn` + `TLS_CONN_ESTIMATED_BYTES`):**
  - `TrackedTlsConn::try_new` reserves `TLS_CONN_ESTIMATED_BYTES = 7_680` bytes (calibrated against
    `(live(400) - live(100)) / 300 = 7,568.7 B` steady-state post-handshake TLS 1.3
    `rustls::ServerConnection` live heap, ratio `1.015x`) in `MemoryClass::Query` before allocating
    `ServerConnection`, releasing 100% on `Drop`.
  - `ClientStream::upgrade_tls` takes `Arc<MemoryManager>` from `runtime.engine.memory_manager()`
    in both `protocol/conn.rs` and `reactor.rs` and stores `TrackedTlsConn` in `Transport::Tls`.

## Tests

- `crates/rizzdb-index/tests/roaring_calibration.rs` (`#[global_allocator] CountingAlloc<System>`):
  - Verifies 16 roaring shapes (live + deserialized across `sparse_1x512`, `sparse_32x256`,
    `array_1000x64`, `range_5000x64`, `portable_run_dense_64`, `portable_run_sparse_256`,
    `sparse_16x300_non_pow2`, `dense_bitset_32`, `mixed_all_three`) all land in `[0.831x, 1.235x]`
    (within `[0.80x, 1.35x]`) with zero drift on drop.
  - Verifies pre-deserialization OOM rejection on both dense bitmaps and a tiny (<512 B) portable
    run-container bomb expanding to 128 KiB, plus `TrackedRoaring::try_insert` rollback on OOM.
- `crates/rizzdb-server/tests/tls_calibration.rs` (`#[global_allocator] CountingAlloc<System>`):
  - Measures `(live(400) - live(100)) / 300` on freshly constructed and real TLS 1.3 post-handshake
    `TrackedTlsConn` instances (`7,568.7 B` actual vs `7,680 B` charged -> `1.015x`, inside
    `[0.80x, 1.35x]`), verifies zero drift on drop, and verifies OOM rejection before
    `ServerConnection::new` allocates.
- Placed the standalone `CountingAlloc` calibration binaries in `rizzdb-index` and `rizzdb-server`
  (rather than `rizzdb-bench`) to preserve the `ADR-0041` crate DAG (`rizzdb-bench` does not depend
  on `rizzdb-index` or `rizzdb-server`).

## Outcome

- Implemented `TrackedRoaring` (`roaring_heap_bytes`, `validate_roaring_and_estimate_heap`,
  `validate_and_deserialize_roaring_metered`) in `rizzdb-index` and `TrackedTlsConn`
  (`TLS_CONN_ESTIMATED_BYTES = 7_680`) in `rizzdb-server`, wired into `PBitmap`, `Candidates`,
  full-text candidate decoding, and `ClientStream::upgrade_tls` (`conn.rs` + `reactor.rs`).
- Verified calibration under `CountingAlloc<System>`: roaring `[0.831x, 1.235x]` across all 16
  shapes; TLS `1.015x` across 300 post-handshake connections; zero drift on drop; pre-allocation
  OOM rejection verified for both wrappers.
- Verified with `scripts/check-closeout.py --pre-push` and `cargo check -p rizzdb-server --no-default-features --tests`.

