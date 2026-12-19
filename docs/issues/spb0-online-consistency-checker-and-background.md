---
id: ISS-spb0
title: "Online consistency checker and background scrubbing"
status: done
priority: P2
milestone: MS-0033
depends: []
created: 2026-12-14
adrs: [ADR-0092]
closed: 2026-12-19
---

# ISS-spb0 — Online consistency checker and background scrubbing

## Goal

Production databases verify themselves after deployment (PostgreSQL `amcheck`, background
scrubbing of checksums). RizzDB checks checksums on read but has no command that verifies a
whole database (WAL vs. manifest vs. `.run` files vs. manifest-registered bitmap/JSON/FTS index
segments vs. `.blb` out-of-row blob files vs. PK ordered unique indexes) and no background scrub
that finds latent corruption before a read does.

When this closes: a read-only `verify` command (CLI and admin API) checks every file's checksums
and cross-structure invariants (index segments and PK ordered unique indexes vs. table rows, `.blb`
references and orphan/missing blobs, manifest vs. files on disk) with bounded memory, a
rate-limited background scrub reports corruption via metrics and logs, and both run in the crash
campaign and the `ISS-5twg` simulator after recovery. The public capability is documented in
`README.md`.

## Outcome

Implemented read-only whole-database online consistency checking (`Engine::verify`,
`Database::verify`, `rizzdb-server verify --data <dir> [--json]`, and `pgwire` `VERIFY [DATABASE]`
gated by `allow_maintenance`) and opt-in rate-limited background checksum scrubbing
(`Engine::scrub_step`, `TaskName::Scrub`, `DatabaseConfig::scrub`, `--scrub-interval-secs`,
`--scrub-bytes-per-sec`), documented in `ADR-0092` and `README.md`:

- **File & format verifiers:** Streaming `verify_blob_file_full` (`rizzdb-log/src/blob.rs`),
  `verify_wal_segments` / `verify_wal_segment_file` (`rizzdb-log/src/wal.rs`),
  `Checkpointer::transient_file_ids` / `allocated_next_id` (`rizzdb-log/src/checkpoint.rs`),
  uncached `RunHandle::verify_all_blocks` (`rizzdb-lsm/src/run/fetch.rs`), and uncached
  `verify_all_blocks` on `BitmapSegmentReader`, `JsonBitmapSegmentReader`, and `FtsSegmentReader`
  (`rizzdb-index`).
- **Online checker & scrubber (`crates/rizzdb-txn/src/verify.rs`):** Holds `FileHold` + blob-GC
  hold to check `MANIFEST-<n>`, `.sys`/`.tbl`/`.idx`/`.run`/`.seg`/`.blb` checksums, WAL segments,
  orphan files, and bounded-chunk cross-structure invariants across `.blb` row refs, PK/secondary
  ordered indexes, and bitmap/JSON/FTS indexes. `scrub_step` selects live targets per step using a
  live-pruned `scrubbed_in_cycle` set (caught and fixed a stale-queue bug during `sim` smoke testing
  where retired compacted `.run`/`.seg` files triggered false `FileMissing`), emits
  `Event::ScrubCorruption`, and updates `ScrubMetrics` (`rizzdb_scrub_*` Prometheus + JSON).
- **Simulator & crash campaign wiring:** Wired post-recovery `verify` and `scrub_step` into
  `crates/rizzdb-bench/src/sim.rs` (`recover_from_vfs`, `verify_liveness`) and
  `crates/rizzdb-bench/src/crash.rs` (main crash recovery loop and backup restore check).
- **Tests:** Added `crates/rizzdb-txn/tests/fast/verify_scrub.rs` (clean row/column DBs, seeded
  corruption across manifest/WAL/`.run`/`.seg`/`.blb`/missing blob/orphan, `scrub_step` metrics +
  events, background worker) and `pgwire_verify_and_cli_and_scrub_metrics` in
  `crates/rizzdb-server/tests/suite/pgwire_basic.rs`.

