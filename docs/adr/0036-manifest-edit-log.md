# ADR-0036 — The manifest as an edit log

- **Status:** accepted
- **Created:** 2026-11-22
- **Related:** [ADR-0002](0002-logical-only-wal.md), [ADR-0014](0014-lsm-row-store.md), [ADR-0019](0019-lock-hold-invariant.md), [ADR-0029](0029-ordered-secondary-indexes-as-table-trees.md), [ADR-0035](0035-resident-projections-retired.md), [ADR-0083](0083-derived-indexes-are-manifest-registered-segments.md), [ADR-0089](0089-out-of-row-blob-storage-for-large-values.md), [ADR-0090](0090-consolidate-primary-key-onto-ordered-unique.md)

## Context

Rewriting a complete `MANIFEST-<n+1>` snapshot plus directory listing and `sync_dir` on every
flush, compaction, or lease update makes every install O(total runs) bytes under the global
manifest mutex. At thousands of runs, recording a single L0 flush rewrites hundreds of kilobytes
and stalls concurrent table maintenance.

## Decision

Represent each `MANIFEST-<n>` file as a **self-contained snapshot header followed by an
append-only stream of salted, CRC-32C-framed `ManifestEdit` records**:

- **O(edit) installs:** Under the manifest mutex, an install validates its atomic `ManifestEdit`
  against the in-memory manifest, appends one small frame, calls `sync_data()`, and applies it in
  memory — with zero directory listing and zero `sync_dir`.
- **Volume-bounded rolling:** The checkpointer rolls to a fresh `MANIFEST-<n+1>` snapshot when
  edit bytes reach `max(manifest_roll_min, snapshot_bytes)`, before `MAX_MANIFEST_LEN` (64 MiB),
  on the first install after reopen (never appending after a crash tear), or after any append/sync
  failure (stranding failed files and suspending deletions until a clean roll succeeds).
- **Strict recovery and manifests-first GC:** Recovery selects the highest-numbered file with a
  CRC-valid snapshot, replays sequential edits, fails closed (`CheckpointCorrupted`, never falling
  back to an older manifest) on holes or invalid edits, and removes superseded manifests (with
  `sync_dir`) strictly before deleting retired runs, segments, or WAL files.

## Alternatives considered

- **Whole-manifest rewrites without directory listing:** Eliminates listing overhead but keeps
  O(total runs) write amplification and `sync_dir` on every install.
- **External `CURRENT` pointer file:** Adds another file and atomic rename per roll when
  "highest-numbered valid manifest" already provides unambiguous selection.
- **Fallback to an older manifest on a corrupt edit:** Unsafe once superseded manifests and their
  referenced runs or WAL segments have been garbage-collected.
- **Append directly to a recovered manifest:** Complicates tear-vs-hole recovery reasoning across
  multiple process lifetimes; rolling on first post-recovery install keeps single-writer semantics.

## Consequences

- Routine flush/compaction installs drop to one small `sync_data()`, keeping manifest mutex hold
  times independent of database size while bounding recovery work to ~2× snapshot size.
- Single-writer ownership per manifest file is assumed throughout; multi-writer replication would
  require revisiting manifest coordination.

*Current specification:* [Storage & WAL](../internals/storage-and-wal.md).
