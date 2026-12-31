# ADR-0092 — Online consistency checker and background scrubbing

- **Status:** accepted
- **Created:** 2026-12-19
- **Amends:** [ADR-0042](0042-maintenance-driver.md), [ADR-0054](0054-sql-checkpoint-and-compact-maintenance.md)
- **Amended by:** [ADR-0101](0101-read-only-offline-verify-via-copy-on-write-vfs.md), [ADR-0105](0105-security-invariants-trust-boundaries-pre-auth.md), [ADR-0107](0107-unified-segmentedindexstore-and-retryable.md)
- **Related:** [ADR-0036](0036-manifest-edit-log.md), [ADR-0083](0083-derived-indexes-are-manifest-registered-segments.md), [ADR-0089](0089-out-of-row-blob-storage-for-large-values.md)

## Context

RizzDB verifies CRC-32C checksums on read, but cold blocks, unqueried index segments, out-of-row
`.blb` payloads, and cross-structure invariants (PK/ordered/bitmap/JSON/FTS indexes vs. live table
rows, manifest vs. files on disk) can harbor latent corruption or drift until read. A whole-database
online checker and rate-limited background scrubber must run concurrently with writers without
polluting block caches, exceeding bounded memory, or reporting false positives against in-flight
checkpoints, compactions, or blob GC.

## Decision

1. **Read-only online `verify` (`Engine::verify` / `Database::verify`):**
   - Acquires a `FileHold` on the active manifest and a blob-GC hold so concurrent checkpoints,
     compactions, and GC cannot unlink referenced files mid-scan.
   - Re-reads and validates `MANIFEST-<n>` on disk; streams every manifest-referenced `.sys`,
     `.tbl`, `.idx`, `.run` (row and column chunks via `ChunkMode::Unaccounted` without touching
     `BlockCache`), `.seg` (bitmap, JSON bitmap, FTS), and `.blb` file (streaming chunk CRCs with
     a `<= 1 MiB` buffer); validates retained WAL segments after `manifest.min_replay_from()`.
   - Detects orphan files on disk outside the union of manifest references, committed uncheckpointed
     blobs, `Checkpointer::transient_file_ids()` (retired/stranded/deferred), and IDs `>= next_id`.
   - Streams live tables in bounded chunks (`scan_chunks`) to cross-check `.blb` references, PK and
     secondary ordered indexes (forward presence, uniqueness, exact count), and ready bitmap, JSON
     bitmap, and FTS indexes.
2. **Public surfaces:**
   - Rust facade: `Database::verify(VerifyOptions)`, `Database::scrub_step()`, and
     `DatabaseConfig::scrub: ScrubConfig` (disabled by default).
   - CLI: `rizzdb-server verify --data <dir> [--storage row|column] [--json]` (exit `0` clean,
     `1` on findings/error).
   - `pgwire` admin command: `VERIFY [DATABASE]`, gated by `allow_maintenance` ([ADR-0054](0054-sql-checkpoint-and-compact-maintenance.md)) and
     disallowed inside transaction blocks.
3. **Rate-limited background scrubbing (`TaskName::Scrub` / `Engine::scrub_step`):**
   - Disabled by default (`ScrubConfig::enabled = false`); enabled via `DatabaseConfig::scrub` or
     `--scrub-interval-secs` / `--scrub-bytes-per-sec`.
   - Selects bounded batches from the currently held manifest (`FileHold` + blob-GC hold) using a
     live-pruned `scrubbed_in_cycle` set so manifest transitions never trigger false `FileMissing`.
   - Reports findings via `Event::ScrubCorruption` (logged via `EventSink`) and exposes
     `ScrubMetrics` (`rizzdb_scrub_*` Prometheus metrics and `"scrub"` JSON metrics).

## Alternatives considered

- **Offline-only checker:** simpler locking, but operators cannot detect bit-rot or verify backups
  on a running server without downtime.
- **Persistent scrub cursor across manifests:** caused false `FileMissing` when compactions retired
  queued `.run`/`.seg` files between rate-limited steps; replaced with live manifest filtering.

## Consequences

- Latent storage corruption and cross-structure drift are detectable on demand (CLI, `pgwire`, Rust)
  and continuously in the background, and both run automatically after recovery in the deterministic
  simulator and crash campaign.
- `verify` holds `FileHold` + blob-GC hold for its duration, deferring physical deletion of retired
  files until the scan completes (same bounded contract as online `backup`).

## Amendments

### 2026-12-22 — [ADR-0101](0101-read-only-offline-verify-via-copy-on-write-vfs.md)

Switches offline `rizzdb-server verify --data` to a two-phase read-only verifier over `StdVfs::open_read_only` + `ReadOnlyOverlayVfs`.

### 2026-12-23 — [ADR-0105](0105-security-invariants-trust-boundaries-pre-auth.md)

Threads cooperative cancellation and `statement_timeout` through online `VERIFY DATABASE` (`EngineInner::verify_with_cancel`).

### 2026-12-23 — [ADR-0107](0107-unified-segmentedindexstore-and-retryable.md)

Fixes `scrub_step` to resolve dropped column tables via `latest_table_def` / `latest_index_def`.
