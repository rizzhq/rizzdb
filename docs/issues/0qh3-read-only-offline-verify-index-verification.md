---
id: ISS-0qh3
title: "Read-only offline verify, index verification accuracy, and release overflow and panic hardening"
status: done
priority: P1
milestone: MS-0042
depends: []
created: 2026-12-22
adrs: [ADR-0101]
closed: 2026-12-22
---

# ISS-0qh3 — Read-only offline verify, index verification accuracy, and release overflow and panic hardening

## Goal

Addresses findings 21 (`STO_verify_false_positive`), 22 (`DUR-verify-not-readonly`, silent
recovery/torn-tail/seg-rebuild), and 29 (`[profile.release] overflow-checks`, reachable `expect` /
`panic!` surface) of the [2026-12-21 review](../reviews/2026-12-21-claude.md), plus all sibling
`verify.rs` bugs found in our codebase audit:

1. **Strictly read-only offline `rizzdb-server verify --data <dir>`:**
   - Implement a read-only open/inspect path for offline `verify` that never acquires a write
     `LOCK` mutation, never deletes spare/orphan WAL segments, never writes a new `MANIFEST-*`,
     and never runs `close()`/`seal_on_close()`. It must succeed on a `chmod -R a-w` directory,
     leave directory file hashes/mtimes byte-identical, and report what WAL replay / torn-tail
     truncation would occur without mutating disk.
   - Surface `RecoveryReport` (`replayed`, `torn_tail`, discarded tail bytes, `orphans_deleted`,
     rebuilt `.seg` files) to server startup logs and the public `rizzdb` API.
2. **Fix all 6 accuracy defects in `crates/rizzdb-txn/src/verify.rs`:**
   - **FTS JSON columns (`verify.rs:1252`):** extract tokens from both `Value::Text` and
     `Value::Json` columns (eliminating false positives on README's `USING FULLTEXT (name, specs)`
     and false negatives on JSON-only FTS indexes).
   - **FTS tokenizer parity (`verify.rs:1253`):** tokenize with `emit_parts = true` matching
     indexing (`PreparedFtsDoc::from_text`, eliminating false positives on hyphenated words like
     `"Wi-Fi"`), and issue exact quoted queries (by `IndexId`) so missing postings cannot hide
     behind prefix/typo fallback.
   - **JSON bitmap parity (`verify.rs:1230-1246, 1388-1411`):** align expected counts with
     `json_bitmap_eval`'s text/numeric coercion and `OverflowPath` rechecks (eliminating false
     positives on mixed `2` / `"2"`, `1.0` / `1`, and `1e2`).
   - **Online build readiness (`verify.rs:1039` vs `1060-1077`):** filter `bitmap_ixs`, `json_ixs`,
     and `fts_ixs` for readiness/coverage just like `ordered_ixs`, avoiding false positives during
     concurrent online index builds.
   - **Revive dead `.blb` cross-check & unify snapshot (`verify.rs:393-398, 1019, 1098-1131`):**
     inspect unresolved blob refs directly before resolution (fixing dead `row.blobs()` code) and
     hold the manifest/blob pin across `begin_read_only()` so file-level and cross-structure checks
     inspect one consistent snapshot; validate row values against `check_row` (catching invalid
     UUID/array values).
   - **Bounded `verify_wal` / `build_scrub_queue`:** restrict verification to segments pinned by
     `FileHold` and never assert `allow_torn_tail = false` on the live active tail segment.
3. **Enable `[profile.release] overflow-checks = true` (A/B measured) & harden panic surface:**
   - Add `[profile.release]` with `overflow-checks = true` in `Cargo.toml` and measure its impact
     with `scripts/bench-smoke.py` A/B against the pre-`MS-0042` baseline.
   - Replace user-input- and disk-corruption-reachable `.expect()`/`panic!` sites with clean errors:
     - `CREATE INDEX` per-table `u16::MAX` check matching `manifest/edit.rs:696` / `wire.rs:309`.
     - `row_sequence(&kv.key)` (`rizzdb-store/src/lsm/read.rs`, `rizzdb-lsm/src/iter.rs`,
       `colscan/*`, `run/fetch.rs`) returning `StorageCorrupted` on malformed key lengths.
     - `crates/rizzdb-txn/src/recovery.rs` and `crates/rizzdb-log/src/wal.rs` recovery `.expect()` /
       direct map indexing returning `WalCorrupted` / `CheckpointCorrupted`.
     - `crates/rizzdb-server/src/wire.rs:1118` (`write_param_description`) returning `io::Error`.

Reproducers: [`STO_verify_false_positive.sql`](../reviews/2026-12-21-claude/STO_verify_false_positive.sql),
[`DUR-verify-not-readonly.txt`](../reviews/2026-12-21-claude/DUR-verify-not-readonly.txt).

When this closes: `STO_verify_false_positive.sql` passes with `VERIFY OK`, `rizzdb-server verify`
passes on a `chmod -R a-w` directory and catches every injected corruption class in a negative
test matrix, `overflow-checks = true` is enabled and A/B measured, and disk/SQL-reachable panics
return structured errors.

## Outcome

Implemented strictly read-only offline verification (`ADR-0101`), fixed all six `verify.rs`
accuracy bugs, surfaced structured recovery telemetry, enabled `[profile.release] overflow-checks = true`
(A/B measured), and converted disk/SQL-reachable panic sites to structured errors:

1. **Strictly read-only offline `verify` (`ADR-0101`):**
   - Added `StdVfs::open_read_only` and `ReadOnlyOverlayVfs` in `crates/rizzdb-log/src/vfs.rs`
     (routing all mutating VFS calls into an in-memory copy-on-write overlay while serving unchanged
     reads directly from the backing VFS).
   - Added `Engine::verify_offline`, `Database::verify_offline`, `Database::verify_offline_vfs`,
     and switched `rizzdb-server verify --data <dir>` to use `verify_offline`: Step 1 validates the
     raw on-disk `MANIFEST-*`, manifest-referenced files, and all WAL segments with
     `require_clean_tail = true` directly on `ro_vfs`; Step 2 opens a temporary `Engine` on
     `ReadOnlyOverlayVfs` (`Maintenance::Manual`) to simulate WAL replay in memory, attach its
     `RecoveryReport` to `VerifyReport::recovery`, check uncheckpointed `.blb` files and orphans,
     and run cross-structure verification without mutating disk.
   - Added `discarded_tail_bytes: u64` (excluding trailing preallocated zero padding) to
     `WalSegment`/`WalReader`/`RecoveryReport`, exposed `Database::recovery_report()`, and emitted
     `discarded_tail_bytes` and `derived_rebuilt` in `rizzdb-server`'s `event=startup_recovery` log
     and `verify` output.
2. **All 6 `verify.rs` accuracy fixes:**
   - Unified the online read-only snapshot under `FileHold` + `_blob_gc_hold`, switched table scans
     to `Txn::scan_chunks_raw` to validate unresolved `.blb` references before resolution and
     enforce `TableDef::check_row` on every live row.
   - Filtered bitmap, JSON bitmap, and FTS indexes for snapshot readiness/coverage (and ignored
     concurrent `DROP INDEX` `Error::NotCovered`), aligned FTS verification with
     `extract_title_body_into` + `tokenize(..., true)` + exact quoted `IndexId` counts
     (`Txn::fts_exact_term_count_by_id`), aligned JSON bitmap verification with
     `match_json_values_row` coercion in a projected pass (`Txn::scan_projected_chunks`), and
     bounded online WAL/scrub checks to pinned segments with `allow_torn_tail = true` on the live
     tail.
3. **Release `overflow-checks = true` & panic hardening:**
   - Enabled `[profile.release] overflow-checks = true` in `Cargo.toml` with
     `[profile.release.package.roaring] overflow-checks = false` preserving third-party SIMD
     bitmap popcount loops, and eliminated redundant per-row overflow checks on provably-bounded
     lane indexing and `u64` counts in `crates/rizzdb-exec/src/kernels.rs` (`grouped_one`,
     `grouped_any`).
   - Interleaved A/B benchmark (`scripts/bench-smoke.py --scale full --rounds 3`, 2-vCPU devbox):
     - Pure `overflow-checks = true` vs baseline: OLTP/SQL mostly `-11.9%..+5.0%`; regressions in
       `fts/pure_bitmap_facets` (`+51.9%`, 0.0312 → 0.0475 ms), `fts/fts_plus_facets_counts`
       (`+39.6%`, 0.0735 → 0.1027 ms), `eshop/Q2` (`+33.0%`, 1.8509 → 2.4608 ms), and `eshop/Q3`
       (`+31.6%`, 1.4870 → 1.9573 ms).
     - After `[profile.release.package.roaring]` + `kernels.rs` tightening vs baseline:
       `fts/pure_bitmap_facets` **`+0.9%`** (0.0296 → 0.0299 ms), `fts/fts_plus_facets_counts`
       `+13.7%` (0.0647 → 0.0735 ms), `sql/*` `-7.1%..+7.9%`, `oltp/*` `+2.1%..+10.3%`,
       `eshop/Q1` `+14.2%` (0.90 → 1.03 ms), `eshop/Q2` `+22.0%` (1.77 → 2.16 ms), `eshop/Q3`
       `+44.7%` (1.34 → 1.94 ms, residual FOR bitpack decode checks in `rizzdb-lsm`).
   - Replaced disk/input-reachable `.expect()` / panicking map indexing in `rizzdb-log` (`wal.rs`,
     `recovery.rs`), `rizzdb-lsm` (`iter.rs`, `colscan/*`, `run/*`), `rizzdb-store` (`lsm/read.rs`),
     `rizzdb-txn` (`recovery.rs`, `json_bitmap.rs`, `fts.rs`, `CREATE INDEX` `u16::MAX` guard), and
     `rizzdb-server` (`wire.rs` `write_param_description` pre-allocation check) with structured
     errors.
4. **Verification:**
   - Live release `rizzdb-server` + `psql` ran `STO_verify_false_positive.sql` parts (a) and (b)
     with `VERIFY OK` (`0` findings); `rizzdb-server verify --data <dir> --json` on a `chmod -R
     a-w` snapshot exited `0` with byte- and mtime-identical files.
   - Added unit/integration regressions covering `ReadOnlyOverlayVfs` on `chmod -R a-w`,
     `verify_offline` on `wal_flip_last` / `wal_truncate_mid` / `wal_zero_from_mid` / corrupt
     `.seg` / 1 MiB preallocated WAL `discarded_tail_bytes`, FTS JSON + hyphenated tokens, JSON
     bitmap mixed numeric/text types, and malformed `row_sequence` keys.
   - Independent review caught 6 edge cases (preallocated zero exclusion in `discarded_tail_bytes`,
     WAL finding dedup, derived rebuild reason prefixes, Step B error preservation, `tokenize(..., false)`
     FTS sampling, `NotCovered` handling, `write_param_description` check order, and `OverlayFile`
     `checked_add`); all fixed and re-verified before close.

