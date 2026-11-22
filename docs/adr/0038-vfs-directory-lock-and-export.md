# 0038. A directory lock and a link-or-copy export in the `Vfs`

- **Status:** Proposed
- **Date:** 2026-11-22
- **Phase / spec:** [phase-26-operations-base](../specs/phase-26-operations-base.md) (Phase 26a for
  the lock, 26b for export)
- **Related:** amends ADR 0011 (the I/O seam) and ADR 0012 (bootstrap leftovers) on acceptance;
  ADR 0039 (the lock's lifetime); ADR 0040 (backup); architecture review P11

## Context

The `Vfs` is one flat directory with create, open, list, rename, remove and syncs
(`crates/nexdb-log/src/vfs.rs:17-62`).
- **Nothing stops two engines from opening one directory.** Both would write manifests, delete
  each other's files and interleave WAL segments.
- **There is no way to place a file in another directory** without reading and rewriting it, and
  there is no hard link. A backup of immutable runs would copy every byte.

LevelDB and RocksDB lock a `LOCK` file with `fcntl(F_SETLK)` and keep a process-wide set of
locked names, because `fcntl` locks are per process and do not conflict within one
(`refs/leveldb/util/env_posix.cc:469-497`; RocksDB `env/fs_posix.cc:190-210`). RocksDB's
checkpoint links immutable files and copies the rest, falling back to copies when a link fails
(`utilities/checkpoint/checkpoint_impl.cc:733-742`).

## Decision

1. **`Vfs::lock(&self) -> Result<Box<dyn VfsLock>>`** takes the directory's exclusive lock, held
   until the guard drops. It is a **required** method, so no wrapper (`CheckedVfs`, the test
   fault wrappers) can lose it to a default.
   - **`StdVfs`** opens `LOCK` (created if missing, never truncated, never deleted) and calls
     `File::try_lock`, which is `flock` on Unix. `flock` locks the open file description, so a
     second open in the same process conflicts too, and no process-wide set is needed.
     `WouldBlock` becomes `Error::DatabaseLocked`.
   - **`SimVfs`** keeps a flag in its shared state: clones behave as processes on one directory,
     and `crash()` returns an unlocked instance.
   - `Engine::create` and `Engine::open` lock before any other file operation.
   - Bootstrap's leftover removal (`checkpoint.rs:882-884`) and every cleanup skip `LOCK`.
     `holds_data` ignores it. A lock file is never deleted: deleting it would let another
     process lock a new inode while the old one is still held.
2. **`Vfs::export(name, len, dest, to, mode) -> Result<Exported>`** places the first `len` bytes
   of `name` into `dest` as the new name `to`.
   - The caller guarantees the bytes are durable and will never change.
   - On `Ok` the content is durable in `dest`; the directory entry is durable after
     `dest.sync_dir()`.
   - The default is a copy (`open_read`, `create`, `append`, `sync`).
   - **`StdVfs`** hard-links when `mode` is `LinkOrCopy`, `dest.local_dir()` is set and `len` is
     the whole file. It copies on `EXDEV`, `EPERM` or `ENOTSUP`.
   - **`SimVfs`** copies the source's durable bytes; fewer durable bytes than `len` is an error.
     The destination's content is durable at once, and its entry is pending until
     `dest.sync_dir()`.
3. **`Vfs::local_dir(&self) -> Option<&Path>`** names the real directory, if any (default
   `None`). Wrappers forward all three methods.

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
  limit.
