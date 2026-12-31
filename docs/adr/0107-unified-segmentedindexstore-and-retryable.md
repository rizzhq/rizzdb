# ADR-0107 — Unified SegmentedIndexStore and retryable derived-index lifecycle

- **Status:** accepted
- **Created:** 2026-12-23
- **Amends:** [ADR-0008](0008-bitmap-index-candidate-superset.md), [ADR-0030](0030-online-index-build-and-representation-drops.md), [ADR-0039](0039-owned-sessions-and-engine-close.md), [ADR-0046](0046-persistent-full-text-indexes-and-lazy-disk.md), [ADR-0049](0049-json-dynamic-subcolumns-sql-path-expressions-and.md), [ADR-0083](0083-derived-indexes-are-manifest-registered-segments.md), [ADR-0092](0092-online-consistency-checker-and-background.md)
- **Amended by:** [ADR-0119](0119-automated-trait-conformance-registry-wrapper.md), [ADR-0124](0124-typed-copy-error-enums-on-low-level-storage-and.md)
- **Related:** [ADR-0041](0041-foundation-crate-and-index-crate.md), [ADR-0042](0042-maintenance-driver.md), [ADR-0106](0106-unified-bounded-filepool-shared-across-run-and.md)

## Context

`bitmap_segments.rs`, `json_bitmap.rs`, and `fts.rs` in `rizzdb-txn` duplicated the same
~1,200–1,400 LOC segment-store orchestration (registry, `RwLock` snapshot publishing, `io_lock`,
memory-slot accounting, delta freezing/flushing, merge scheduling, checkpoint staging, deferred
file retirement, and recovery replay/finalization), creating 46% intra-subsystem duplication in
`seg-orch` and causing fixes to diverge across families (e.g., `ENOSPC` fallback existed only for
FTS delta flushes, `close.enter()` was omitted for Bitmap builds, and `BitmapSnapshot::covers`
rejected cross-table timestamps).

Following a plugin/manager split, segment orchestration is family-agnostic while only the
binary codec, delta algebra, and query evaluation differ per family.

## Decision

1. **`SegmentFamily` + `SegmentedIndexStore<F>` (`crates/rizzdb-txn/src/seg_store.rs`)**:
   - Factor all shared per-index state (`SegmentIndexState<F>`, `LiveSegmentIndex<F>`), registry,
     wait-free snapshot publication, `MemoryManager` accounting, `open_readers` tracking, delta
     flush/merge orchestration, checkpoint staging (`CapturedSegmentIndex<F>`,
     `StagedSegmentCheckpoint<F>`), and recovery helpers (`RecoveredSegMap<F>`) into one generic
     `SegmentedIndexStore<F: SegmentFamily>`.
   - Expose an object-safe `DerivedIndexStore` trait implemented by `SegmentedIndexStore<F>` so
     `EngineInner::derived_stores()` drives maintenance, budget eviction, GC horizon capping,
     checkpoint capture, `DROP INDEX`/`DROP TABLE` retirement, and `Engine::close` uniformly across
     all 3 families.

2. **Retryable post-commit build state machine & `close.enter()` gating**:
   - Replace `building: bool` with `BuildState::{Live, ActiveScan { .. }, PendingRetry { .. }}`.
   - Gate all post-commit builds with `close.enter()` and check closing at scan chunk boundaries.
   - During `ActiveScan`, spill concurrent `> S` deltas into staged temp `.seg` files so RAM stays
     bounded during long base scans.
   - On transient build/install errors (including `ENOSPC` during base rebuild on reopen),
     transition to `PendingRetry`, release the `SnapshotPin` and buffered deltas, and retry from a
     fresh snapshot in background maintenance after backoff.
   - Mark `st.dropped = true` inside `CommitSection` on `DROP INDEX`/`DROP TABLE` before any
     manifest `Remove` edit so concurrent flushes/builds cannot resurrect a dropped index.

3. **Unified Step 5b `ENOSPC` fallback & correctness fixes**:
   - Apply tight-disk `Error::Io` fallback uniformly across Bitmap, JsonBitmap, and Fulltext in
     recovery (retaining `active` in RAM + unchanged `replay_from` on delta-flush `ENOSPC`, and
     entering `PendingRetry` on base-rebuild `ENOSPC`).
   - Fix `BitmapSnapshot::covers` to `self.lower <= read_ts` (matching JsonBitmap and FTS) and fix
     `scrub_step` to resolve dropped column tables via `latest_table_def`/`latest_index_def`.

## Consequences

- Eliminates the 3× copy-pasted `.seg` orchestration and recovery code, dropping `seg-orch`
  intra-duplication below 15% and bringing `Det-Struct >= 6.5`.
- Every lifecycle, durability, memory-bound, and `ENOSPC` invariant is implemented once and
  enforced uniformly across Bitmap, JsonBitmap, and Fulltext.

## Amendments

### 2026-12-28 — [ADR-0119](0119-automated-trait-conformance-registry-wrapper.md)

Enrolls `SegmentDelta`, `SegmentReader`, `SegmentCache`, `SegmentFamily`, and `DerivedIndexStore` in `xtask` `REGULATED_TRAITS`.

### 2026-12-29 — [ADR-0124](0124-typed-copy-error-enums-on-low-level-storage-and.md)

Replaces `Result<_, String>` in derived-segment recovery monotonicity checks with typed `SegmentMonotonicityError`.
