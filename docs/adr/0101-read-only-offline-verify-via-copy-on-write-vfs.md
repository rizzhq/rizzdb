# ADR-0101 — Read-only offline verify via copy-on-write VFS overlay and release overflow checks

- **Status:** accepted
- **Created:** 2026-12-22
- **Amends:** [ADR-0011](0011-deterministic-io-and-simulation.md), [ADR-0023](0023-group-commit-and-watermarks.md), [ADR-0038](0038-vfs-directory-lock-and-export.md), [ADR-0089](0089-out-of-row-blob-storage-for-large-values.md), [ADR-0092](0092-online-consistency-checker-and-background.md)
- **Amended by:** [ADR-0113](0113-per-collection-rust-1-100-allocator-integration.md)
- **Related:** [ADR-0083](0083-derived-indexes-are-manifest-registered-segments.md), [ADR-0088](0088-unified-memorymanager-for-engine-query-txn-spill.md)

## Context

Offline verification (`rizzdb-server verify --data <dir>`) previously called `Database::open_with`
and `Database::close`, performing full mutable recovery on the target directory: opening `LOCK`
for write, deleting spare/orphan files, replaying WAL into new `.run`/`.seg` files, installing a
new `MANIFEST-*`, truncating torn WAL tails, and sealing a new empty WAL segment on close. This
failed on `chmod -R a-w` snapshots and destroyed forensic evidence of torn WAL tails or corrupt
derived segments (turning damaged-tail directories into false `VERIFY OK`).

Separately, `verify.rs` had six accuracy bugs (FTS skipping JSON columns and using `emit_parts =
false` + unquoted prefix/typo queries, JSON bitmap verification ignoring text/numeric coercion,
unfiltered online builds for bitmap/JSON/FTS indexes, dead `.blb` row-ref checks after transparent
resolution, split manifest/read-only snapshots, and unpinned/active-tail WAL scans), while
`[profile.release]` ran with `overflow-checks = false`.

## Decision

1. **Strictly read-only offline `verify` via `StdVfs::open_read_only` + `ReadOnlyOverlayVfs`:**
   - `StdVfs::open_read_only(dir)` opens an existing directory without calling `create_dir_durable`
     or touching disk.
   - `ReadOnlyOverlayVfs` wraps a read-only backing `Arc<dyn Vfs>`, serving unchanged reads
     directly from the backing store while routing every mutating VFS call (`create`, `open`,
     `create_preallocated`, `rename`, `remove`, `sync_dir`, `lock`) into an in-memory copy-on-write
     overlay. Zero writes can reach the backing directory by construction, including on `chmod -R
     a-w` directories.
   - `Engine::verify_offline(ro_vfs, cfg, options)` (and `Database::verify_offline`) runs in two
     phases:
     1. **Raw on-disk check (direct on `ro_vfs`):** reads the real on-disk `MANIFEST-*`, verifies
        every manifest-referenced `.sys`/`.tbl`/`.run`/`.idx`/`.seg`/`.blb` file, checks orphans,
        and validates every on-disk WAL segment with `require_clean_tail = true` so torn/flipped/
        truncated/zeroed tails and corrupt `.seg` files are always reported before any replay.
     2. **In-memory overlay cross-structure check:** opens a temporary `Engine` on
        `ReadOnlyOverlayVfs(ro_vfs)` (`workers: 0`) so uncheckpointed WAL replays strictly in
        memory, records its `RecoveryReport` (`replayed`, `torn_tail`, `discarded_tail_bytes`,
        `derived_rebuilt`), runs cross-structure verification, and drops without touching disk.
2. **Recovery observability:**
   - `RecoveryReport` adds `discarded_tail_bytes: u64` (propagated from `WalReader`) and is
     exposed publicly on `Database::recovery_report()`; `rizzdb-server` logs structured startup
     recovery summaries including torn-tail discarded bytes, orphan deletions, and `.seg` rebuilds.
3. **`verify.rs` accuracy parity:**
   - Pin the read-only snapshot while holding manifest `FileHold` and `_blob_gc_hold`.
   - Scan unresolved rows via `Txn::scan_chunks_raw` to verify raw `row.blobs()` before resolving,
     and validate every resolved row with `TableDef::check_row`.
   - Filter bitmap, JSON bitmap, and FTS indexes for snapshot readiness/coverage matching ordered
     indexes; use `extract_title_body_into` + `tokenize(..., true)` + exact quoted `IndexId` FTS
     queries; evaluate JSON bitmap expected counts with `match_json_values_row` coercion parity;
     restrict `verify_wal` and `build_scrub_queue` to segments pinned by `FileHold` and allow
     active-tail writes during online verification.
4. **Release overflow checks & panic hardening:**
   - Enable `[profile.release] overflow-checks = true` in workspace `Cargo.toml` (with
     `[profile.release.package.roaring] overflow-checks = false` preserving third-party SIMD
     bitmap popcount loops; A/B measured via `scripts/bench-smoke.py`), and convert
     disk-corruption/user-input-reachable `.expect()` / direct map-indexing sites in `rizzdb-lsm`,
     `rizzdb-store`, `rizzdb-log`, `rizzdb-txn`, and `rizzdb-server` into structured
     `StorageCorrupted` / `WalCorrupted` / `InvalidInput` errors.

## Alternatives considered

- **Opening the real directory with a `read_only: bool` flag threaded through `Engine::open`:**
  high risk of a missed write path (spares cleanup, lease extension, spill, `.seg` flush,
  `seal_on_close`) mutating disk or failing on `chmod -R a-w`. A VFS-level copy-on-write overlay
  over a read-only `StdVfs` makes disk mutation structurally impossible while reusing the exact
  recovery replay engine for cross-structure verification.

## Consequences

- `rizzdb-server verify --data <dir>` is byte-for-byte non-destructive, succeeds on `chmod -R a-w`
  backups/snapshots, catches torn WAL tails and corrupt `.seg` files without masking them, and
  eliminates false positives on healthy JSON/FTS/online-build databases.
- Release builds check integer arithmetic for overflow with measured benchmark impact recorded in
  the dedicated online verification command.

## Amendments

### 2026-12-24 — [ADR-0113](0113-per-collection-rust-1-100-allocator-integration.md)

Switches `VerifyResources` to lock-free atomic counters and allowlists standalone `verify/offline.rs` for `MemoryManager::new`.
