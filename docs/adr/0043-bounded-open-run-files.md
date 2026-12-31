# ADR-0043 — A bound on open run files

- **Status:** accepted
- **Created:** 2026-12-02
- **Amends:** [ADR-0014](0014-lsm-row-store.md)
- **Amended by:** [ADR-0106](0106-unified-bounded-filepool-shared-across-run-and.md)
- **Related:** [ADR-0011](0011-deterministic-io-and-simulation.md)

## Context

Every open `RunHandle` kept its run file open for its whole life: one file descriptor per run,
about 24 per million rows. The 50 M-row load needed a raised `ulimit -n`, and a
database with enough runs fails with `EMFILE` on the usual soft limit of 1024, which the WAL,
the manifest and the server's sockets share. Bounding open run descriptors has remained an open operational requirement,
with two candidate fixes: an fd cache or coalescing small runs.

## Decision

1. **An LRU cache of open run files per engine.** `rizzdb_lsm::RunFiles` keeps at most
   `LsmConfig::max_open_runs` run files open (default 512, `DEFAULT_MAX_OPEN_RUNS`; tiny 8),
   shared by every LSM table of the engine (`LsmEnv::files`).
2. **Handles read through it.** `RunHandle::with_files` hands the file the open checked to the
   cache; every data read (`read_block_bytes`, `read_chunk`) takes the file from the cache,
   which reopens it by name if it closed it. A handle opened without it (tests, a backfill's
   temporary runs) keeps its own file, as before.
3. **A reopen is checked by length.** The file is immutable and is deleted only once its last
   handle drops, so the name still names the checked file; the
   reopen compares the length with the manifest's `RunRef` and fails with `StorageCorrupted`
   otherwise. The footer, header and meta checks are not repeated.
4. **No I/O under the cache's lock**; a read keeps its file (`Arc`) until it returns, so an
   eviction never closes a file under a reader. The bound is on the cache: open run files are
   at most `max_open_runs` plus the reads in flight.
5. **A dropped handle forgets its file** before it retires the run, so a retired run's file is
   closed once its last read returns.

## Alternatives considered

- **Coalescing small runs** (merging them during trivial moves): reduces the count but sets no
  bound; the count still grows with the data.
- **Opening per read** (no cache): a system call per block-cache miss.
- **A per-table bound:** the limit is the process's, so the bound is the engine's.

## Consequences

- An engine opens at most `max_open_runs` run files however large the data; a working set of
  runs above the bound reopens files on block-cache misses (counted: `LsmStats::run_file_reopens`,
  `run_file_evictions`, `open_run_files`).
- The run's metadata (index, filter, properties) stays pinned per handle as before; only the
  file descriptor is bounded.
- A reopen that fails (`EMFILE` from other files, a removed file) fails the read with its
  `Io` error, as a failed read did before.

## Amendments

### 2026-12-23 — [ADR-0106](0106-unified-bounded-filepool-shared-across-run-and.md)

Backs `RunFiles` with the sharded engine-wide `rizzdb_log::FilePool` (`O(1)` intrusive LRU + singleflight reopen) shared across `.run`, `.seg`, `.blb`, and spill files.
