---
id: ADR-0038
title: "A directory lock and a link-or-copy export in the `Vfs`"
status: accepted
created: 2026-11-22
note: "(Phase 26a/26b); superseded in part: the hard-link export was cut; amended in Phase 29a (export vestiges removed); amended in Phase 30a (`create` removes only its own leftovers)"
---

# ADR-0038 — A directory lock and a link-or-copy export in the `Vfs`

- **Status:** Accepted (2026-11-22, with the Phase 26 spec; revised after the Phase 26 spec's review round 1, 2026-11-22)
- **Audit (2026-11-26):** Superseded in part: the hard-link export (decision 3) was cut (P2 decision log rows 41, 60). The body below is the decision as accepted; what no longer
  holds is listed in [Amendments (ADR audit, 2026-11-26)](#amendments-adr-audit-2026-11-26).
- **Amended:** 2026-11-26, Phase 29a: the export vestiges (`ExportMode`, `Exported`,
  `Vfs::local_dir`) are removed; `Vfs::export` returns the bytes copied ([Amendments (Phase
  29a)](#amendments-phase-29a-2026-11-26)).
- **Amended:** 2026-11-27, Phase 30a item 2: bootstrap removes only the names an interrupted
  `create` writes; any other name fails `create` with `DirectoryNotEmpty` ([Amendments (Phase
  30a)](#amendments-phase-30a-2026-11-27)).
- **Date:** 2026-11-22
- **Phase / spec:** [phase-26-operations-base](../archive/phases/phase-26-operations-base.md) (Phase 26a for
  the lock, 26b for export)
- **Related:** amends ADR-0011 (the I/O seam) and ADR-0012 (bootstrap leftovers) on acceptance;
  ADR-0039 (the lock's lifetime); ADR-0040 (backup); architecture review P11

## Context

The `Vfs` is one flat directory with create, open, list, rename, remove and syncs
(`crates/rizzdb-log/src/vfs.rs:17-62`).
- **Nothing stops two engines from opening one directory.** Both would write manifests, delete
  each other's files and interleave WAL segments.
- **There is no way to place a file in another directory** without reading and rewriting it, and
  there is no hard link. A backup of immutable runs would copy every byte.

LevelDB and RocksDB lock a `LOCK` file with `fcntl(F_SETLK)` and keep a process-wide set of
locked names, because `fcntl` locks are per process and do not conflict within one
(LevelDB's `PosixLockTable`, `refs/leveldb/util/env_posix.cc:499`, used by `LockFile`, `:656`;
RocksDB `env/fs_posix.cc:190-210`). RocksDB's
checkpoint links immutable files and copies the rest, falling back to copies when a link fails
(`utilities/checkpoint/checkpoint_impl.cc:733-742`).

## Decision

1. **`Vfs::lock(&self) -> Result<Box<dyn VfsLock>>`** takes the directory's exclusive lock, held
   until the guard drops. It is a **required** method, so no wrapper (`CheckedVfs`, the test
   fault wrappers) can lose it to a default.
   - **`StdVfs`** opens `LOCK` (created if missing, never truncated, never deleted) and calls
     `File::try_lock`, which is `flock` on Unix. `flock` locks the open file description, so a
     second open in the same process conflicts too. `WouldBlock` becomes
     `Error::DatabaseLocked`.
   - **`StdVfs` also keeps a process-wide set** of the canonical lock paths it holds, checked
     before `try_lock`. On Linux NFS, `flock` is emulated with POSIX locks, which do not exclude
     within one process; the set restores that.
   - **`SimVfs`** keeps a flag in its shared state: clones behave as processes on one directory,
     and `crash()` returns an unlocked instance.
   - `Engine::create` and `Engine::open` lock before any other file operation.
   - Bootstrap's leftover removal (`checkpoint.rs:882-884`) and every cleanup skip `LOCK`.
     `holds_data` ignores it. A lock file is never deleted: deleting it would let another
     process lock a new inode while the old one is still held.
2. **`Vfs::exists(name) -> Result<bool>`** (required) is a stat. Cleanup's tolerant remove uses
   it instead of a listing.
3. **`Vfs::export(name, len, dest, to, mode) -> Result<Exported>`** (required) places the first
   `len` bytes of `name` into `dest` as the new name `to`.
   - The caller guarantees the bytes are durable and will never change.
   - On `Ok` the content is durable in `dest`; the directory entry is durable after
     `dest.sync_dir()`.
   - A shared helper `copy_export` does the copy (`open_read`, `create`, `append`, `sync`).
     Implementations without links call it.
   - **`StdVfs`** hard-links when `mode` is `LinkOrCopy`, `dest.local_dir()` is set and `len` is
     the whole file. It copies on `EXDEV`, `EPERM` or `ENOTSUP`.
   - **`SimVfs`** copies the source's durable bytes; fewer durable bytes than `len` is an error.
     The destination's content is durable at once, and its entry is pending until
     `dest.sync_dir()`.
4. **`Vfs::local_dir(&self) -> Option<&Path>`** (required) names the real directory, if any.
   All four methods are required, so every wrapper (`CheckedVfs` and the test fault wrappers)
   forwards them explicitly; a default would let a wrapper silently lose a lock or a link.

## Alternatives considered

- **`fcntl` locks with a process-wide set** (LevelDB, RocksDB). They are equivalent on local
  file systems, but `fcntl` locks are released by any `close` of the file in the process. That
  pitfall is why SQLite's `os_unix.c` tracks every open of a file; `flock` avoids it.
- **A lock file created with `create_new` and deleted on close.** A crash leaves it behind, and
  telling a stale file from a live holder needs pids and clocks.
- **A copy-only export.** It is correct, but it doubles a backup's I/O for files that never
  change. It is the spec's first cut if the phase runs long.
- **Links across `Vfs` instances in `SimVfs`.** Both copies have the same durability in the crash
  model, so a link model would test nothing more.

## Consequences

- Opening a directory twice is an error, not a corruption. Tests that kept two engines on one
  `SimVfs` must be rewired.
- Exported files share inodes with the source when linked. Callers must export only write-once
  files: runs, `.sys`, `.idx` and `.tbl` files, and sealed WAL segments, which are never reused.
  Never the active segment or a manifest.
- `flock` on network file systems (NFS, some FUSE) may not exclude other hosts. This is a known
  limit. The process-wide set covers only the same process.
- Rust opens files with `O_CLOEXEC`, so the lock does not pass through `exec`. A `fork` without
  `exec` shares the open file description, and with it the lock; RizzDB never forks.

## Amendments (ADR audit, 2026-11-26)

Every ADR was checked against the code on `main` and against later ADRs (P2 decision log row 72).
The body above is unchanged. What it says that is no longer true:

- **Cut:** `StdVfs::export` does not hard-link. Every `Vfs` copies in every mode; `ExportMode::LinkOrCopy`, `Exported::Linked` and `Vfs::local_dir` remain as unused vestiges, to be removed in P3 Phase 29. Exported files never share inodes (P2 decision log rows 41, 60; the link returns with replication in P5 if seeding needs it, row 63).
- Still holds: the directory lock (`flock` plus a process-wide path set) and `exists`.

## Amendments (Phase 29a, 2026-11-26)

### 2026-11-26, Phase 29a: export vestiges removed

The vestiges the audit amendment above names are deleted ([Phase 29a
spec](../archive/phases/phase-29a-deletion.md), "Vestiges"; work item 4): `ExportMode`, `Exported` and
`Vfs::local_dir` are gone from the trait and every implementor and wrapper.
`Vfs::export(name, len, dest, to)` takes no mode and returns `Result<u64>`, the bytes copied
(`len`); `copy_export` likewise. Decision 3's link-or-copy choice and decision 4's
`local_dir` no longer exist in the code; a link returns, if ever, with its own decision (P5
replication, P2 decision log row 63).

## Amendments (Phase 30a, 2026-11-27)

### 2026-11-27, Phase 30a item 2: bootstrap removes only the names `create` writes

Decision 1's "bootstrap's leftover removal" (and ADR-0012's "`create` removes" the leftovers of
an interrupted bootstrap) removed every name but `LOCK` from a directory without data, a user's
file included. It now removes only an allow-list of the names an interrupted `create` can leave
([Phase 30a spec](../archive/phases/phase-30a-review-defects.md), item 2): `LOCK` (kept), a `.sys` file
with id 0 or 1, a manifest name, a P0 checkpoint at timestamp 0, a WAL segment name without
data, and a spare (`wal-spare-<n>.spare`); no writer on the create path uses a temporary name.
Any other name fails `create` with `Error::DirectoryNotEmpty { name }` before anything is
removed. `LOCK` is still never deleted.
