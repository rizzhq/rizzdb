---
id: ISS-p1va
title: "Unify commit validation, FK conflict recording, and index-delta contracts across normal, chunked, and DDL commits"
status: done
priority: P0
milestone: MS-0042
depends: [ISS-0yxa]
created: 2026-12-21
closed: 2026-12-22
---

# ISS-p1va — Unify commit validation, FK conflict recording, and index-delta contracts across normal, chunked, and DDL commits

## Goal

Addresses finding 4 (`TXN-fk-chunked-commit-orphans`) of the
[2026-12-21 review](../reviews/2026-12-21-claude.md) and eliminates the structural divergence
between `commit_normal`, `commit_chunked`, and `commit_with_ddl` that caused multiple silent
correctness defects:

1. **Symmetric FK conflict recording & parent schema validation in chunked commits:**
   Extend `ChunkedCommitConflict` (`crates/rizzdb-txn/src/conflict.rs`) to record `key_refs` (or
   per-parent-index reference sets) so `index_referenced_after` sees chunked child commits in both
   commit orders (chunked child vs normal parent delete, and chunked child vs chunked parent
   delete). Also validate every referenced parent `(table, index)` liveness and `index_version` in
   `commit_chunked`, matching `commit_normal` (`commit.rs:936-946`).
2. **Unify shared commit validation & delta-building helpers across all three commit paths:**
   - Enforce ADR-0030 online unique-index completion (`index_complete && !probed_complete`) in
     `commit_chunked` (currently omitted, allowing duplicate unique keys on concurrent backfill).
   - Share the `skip_index` non-indexed `Patch` guard in `build_chunk_mutation` (currently emits
     spurious secondary ordered-index deltas on non-indexed updates).
   - Enforce `admit_storage`, `check_encoded_key_len`, `has_unprepared_indexes` re-check under
     `CommitGuard`, pressure-scaled `ConflictTable` pruning, and `commit_times`/`sync_stats`
     recording consistently across `commit_normal`, `commit_chunked`, and `commit_with_ddl`.
3. **Eliminate silent data loss on spilled writes + staged DDL:**
   Fix `commit_traced` (`commit.rs:208-217`) and `commit_with_ddl` (`txn/ddl.rs:2326`) /
   `has_writes` / `has_changes` / `create_index_def` so a transaction that spilled writes before
   staging DDL either commits spilled writes atomically with DDL or explicitly forbids mixing
   without ever silently dropping spilled rows.

Reproducer: [`TXN-fk-chunked-commit-orphans.py`](../reviews/2026-12-21-claude/TXN-fk-chunked-commit-orphans.py).

When this closes: `commit_normal`, `commit_chunked`, and `commit_with_ddl` share one validation
and index-delta contract; concurrent FK, online unique-index backfill, non-indexed `Patch`, and
spilled+DDL tests pass on both normal and chunked paths in row and column storage.

## Behavior

1. **Symmetric FK conflict recording & parent schema validation (`conflict.rs`, `commit.rs`):**
   - `ChunkedCommitConflict` records `key_refs` (exact per-`(TableId, IndexId)` key sets up to
     `MAX_CHUNKED_KEY_REFS_PER_INDEX = 4096`, promoting overflowed `(TableId, IndexId)` pairs into
     conservative `ref_indexes`) and accounts their heap bytes in `finalize_bytes`.
   - `ConflictTable::index_referenced_after` checks both `KeySpace::IndexRef` and `self.chunked`
     summaries; `ConflictTable::find_chunked_conflict` checks both chunked-parent-vs-earlier-chunked-child
     and chunked-child-vs-earlier-chunked-parent FK conflicts.
   - `commit_chunked` validates every referenced parent `(table, index)` liveness and
     `index_version` against the latest catalog, matching `commit_normal`.
2. **Unified commit validation, delta building, admission, and pruning (`ordered.rs`, `commit.rs`, `ddl.rs`, `lib.rs`):**
   - Shared `row_ordered_index_deltas` enforces the `skip_index` non-indexed `Patch` guard,
     blob slot resolution, and `check_encoded_key_len` identically across `prepare()`,
     `build_chunk_mutation()`, and `prepare_dml_for_ddl_commit()`.
   - `TxnIndexes::unprobed_unique_indexes` enforces ADR-0030 (`index_complete && !probed_complete`)
     in `commit_chunked` under `CommitGuard`.
   - `commit_chunked` calls `engine.admit_storage`, checks `check_encoded_key_len` before WAL
     append, uses the shared `pressure_scaled_prune_budget`, and records `commit_times`.
   - `publish_chunked_unlocked` re-checks `has_unprepared_indexes` across all three derived index
     stores under `CommitGuard` and re-prepares outside `CommitGuard` if a concurrent `CREATE INDEX`
     raced.
3. **No silent data loss on spilled writes + staged DDL (`spill.rs`, `ddl.rs`):**
   - `Txn::has_changes()` checks `self.has_any_writes() || self.has_staged_ddl()`.
   - `Txn::ensure_staged_ddl()` returns `Result<&mut StagedCatalog>`: if `self.spilled.is_some()`,
     it either materializes spilled writes back into memory (when `savepoints.is_empty()` and
     `total_write_bytes <= MAX_RECORD`) or rejects the DDL with `Error::TransactionTooLarge`
     (never silently dropping spilled rows). `commit_with_ddl` enforces `self.spilled.is_none()`.

## Tests

- `rizzdb-txn` unit + fast tests:
  1. `conflict.rs` unit tests: chunked child `key_refs` detected by `index_referenced_after` (exact
     and overflowed `ref_indexes`), and symmetric `find_chunked_conflict` for chunked parent vs
     chunked child.
  2. Concurrent FK orphan prevention across all commit-order combinations: chunked child vs normal
     parent delete (both orders) and chunked child vs chunked parent delete (`TXN-fk-chunked-commit-orphans`).
  3. Parent table `DROP TABLE` / `DROP INDEX` concurrent with chunked child insert fails with
     `SchemaChanged` / `UnknownTable`.
  4. Online unique-index backfill completing concurrently with a chunked commit aborts with
     `SchemaChanged` (`ADR-0030`).
  5. Non-indexed `Patch` in a chunked commit emits zero spurious secondary ordered-index entries
     (clean `verify` and exact ordered-index scans).
  6. Spilled writes + staged DDL: unspills cleanly when `<= MAX_RECORD` without savepoints (zero
     dropped rows, including direct `add_column` as the first DDL) and returns `TransactionTooLarge`
     (never silently dropping spilled rows) when `> MAX_RECORD` or under active savepoints.
  7. Cancelled-only spilled table with a live derived bitmap index alongside a live write to another
     table commits cleanly without deadlocking `publish_chunked_unlocked`.

## Outcome

Unified commit validation, symmetric foreign-key conflict tracking, and ordered-index delta
building across `commit_normal`, `commit_chunked`, and `commit_with_ddl`:

- Extended `ChunkedCommitConflict` (`crates/rizzdb-txn/src/conflict.rs`) with exact per-index
  `key_refs` (capped at `MAX_CHUNKED_KEY_REFS_PER_INDEX = 4_096` before promoting to index-level
  `ref_indexes`), wired into `ConflictTable::index_referenced_after`, `find_chunked_conflict`, and
  `commit_chunked` together with referenced parent `(table, index)` liveness and `index_version`
  validation.
- Extracted shared `row_ordered_index_deltas`, `pressure_scaled_prune_budget`, and
  `check_write_encoded_key_lens` helpers (`crates/rizzdb-txn/src/txn/commit.rs`), added
  `TxnIndexes::unprobed_unique_indexes` (`crates/rizzdb-index/src/ordered.rs`) to enforce
  `ADR-0030` online unique-index completion in `commit_chunked`, added `admit_storage` and
  `commit_times` recording to `commit_chunked`, filtered cancelled-only tables out of post-chunk
  metadata, and added `has_unprepared_indexes` re-check/retry in `publish_chunked_unlocked`
  (`crates/rizzdb-txn/src/lib.rs`).
- Fixed `Txn::has_writes` / `Txn::has_changes` to account for spilled writes, added atomic
  `SpilledWriteSet::materialize_into` (`crates/rizzdb-txn/src/txn/spill.rs`) and
  `Txn::prepare_for_staged_ddl` (`crates/rizzdb-txn/src/txn/ddl.rs`) called before staging DDL or
  opening internal DDL savepoints (`create_index_def`, `drop_table`, `truncate_table`,
  `add_column`/`add_column_with_bound`, `drop_column`, `ensure_staged_ddl`), and guarded
  `commit_with_ddl` against spilled writes so spilled rows are never silently dropped.
- Passed independent fresh-agent commit-section review (all 5 findings — including a critical
  cancelled-only derived-index retry loop and `add_column` internal-savepoint unspill ordering —
  fixed and covered by regression tests) and full `scripts/check-closeout.py --pre-push`.

