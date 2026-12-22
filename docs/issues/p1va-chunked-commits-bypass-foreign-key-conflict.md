---
id: ISS-p1va
title: "Unify commit validation, FK conflict recording, and index-delta contracts across normal, chunked, and DDL commits"
status: planned
priority: P0
milestone: MS-0042
depends: [ISS-0yxa]
created: 2026-12-21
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
