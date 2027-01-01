# ADR-0011 — Deterministic I/O seam and simulation testing

- **Status:** accepted
- **Created:** 2026-10-31
- **Related:** [ADR-0002](0002-logical-only-wal.md), [ADR-0003](0003-single-commit-sequencer.md), [ADR-0017](0017-conflict-table-and-two-horizons.md), [ADR-0050](0050-minimal-runtime-dependency-surface-and-optional.md), [ADR-0105](0105-security-invariants-trust-boundaries-pre-auth.md), [ADR-0119](0119-automated-trait-conformance-registry-wrapper.md), [ADR-0123](0123-closure-scoped-io-uring-iobatch-over-workslabs.md)

## Context

Recovery bugs show up only under specific crash points and partial writes. Real-process
crash testing is slow and not reproducible. The README asks for crash injection before and
after log flush, publication, checkpoint and compaction, and every failure must be
reproducible.

## Decision

### Vfs

- All file I/O goes through a `Vfs` trait (open, create, read, append, fsync, rename, delete,
  directory fsync, list). No file-truncate primitive is needed: torn WAL tails are never truncated in place
  ([ADR-0002](0002-logical-only-wal.md)). Production uses `StdVfs`.
- `SimVfs` keeps files in memory and models durability like a conservative POSIX filesystem:
  - file contents are durable only after fsync of that file,
  - **create, delete and rename** of a directory entry are durable only after fsync of the
    directory,
  - on a simulated crash it keeps a random, seed-determined subset of non-durable changes,
    including torn writes at 512-byte sector granularity and zero-filled tails.
- `SimVfs` can inject `write` and `fsync` errors.

### Scheduling

- All concurrency in simulation tests runs on a seeded deterministic executor, through an
  `Executor` trait:
  - background work (compaction, index builds, checkpoints, commit-stream consumers),
  - **the test's transaction drivers**.
- Real OS threads are used only in `loom` tests and in separate non-deterministic stress tests.
- All randomness in tests comes from a seed, printed on failure and overridable with
  `RIZZDB_SEED`.
- `loom` is used for the commit-section, publication and snapshot-registry core ([ADR-0003](0003-single-commit-sequencer.md),
  [MVCC & Transactions](../internals/mvcc-and-transactions.md)), where real atomics and locks are involved.

## Alternatives considered

- **Kill-the-process tests on a real filesystem:** realistic, but slow, non-deterministic and
  dependent on the filesystem. Can be added later as a smoke test.
- **Fail points (`fail` crate) only:** injects errors but does not model lost unsynced data.

## Consequences

- Engine code must not call `std::fs` or spawn threads directly; the only exception is the
  `ThreadExecutor` in `rizzdb-txn`. Reviews check this, and a
  clippy `disallowed_methods` lint enforces it.
- Engine code that blocks (locks, waiting on a queue) must be usable from the deterministic
  executor, with explicit mapping rules for blocking operations.
- `SimVfs` is a meaningful amount of code. It is built minimally and extended only
  as new storage capabilities require it.

*Current specification:* [Memory & I/O](../internals/memory-and-io.md).
