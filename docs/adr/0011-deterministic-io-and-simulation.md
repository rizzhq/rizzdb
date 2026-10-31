# 0011. Deterministic I/O seam and simulation testing

- **Status:** Proposed
- **Date:** 2026-10-31
- **Phase / spec:** phase-1 (Vfs), phase-2 (scheduler)
- **Related:** ADR 0002, ADR 0003, README "Correctness and testing strategy"

## Context

Recovery bugs show up only under specific crash points and partial writes. Real-process
crash testing is slow and not reproducible. The README asks for crash injection before and
after log flush, publication, checkpoint and compaction, and every failure must be
reproducible.

## Decision

- All file I/O goes through a `Vfs` trait (open, read, write, fsync, rename, delete,
  directory fsync, list). Production uses `StdVfs`.
- `SimVfs` keeps files in memory and models durability: data is durable only after fsync,
  and rename is durable only after directory fsync. On a simulated crash it keeps a random,
  seed-determined subset of unsynced writes, including torn writes at sector granularity. It
  can also inject `fsync` and `write` errors.
- Background work (compaction, index build, checkpoints) runs through an `Executor` trait.
  Tests use a seeded deterministic executor, which makes interleavings reproducible.
- All randomness in tests comes from a seed, printed on failure and overridable with
  `NEXDB_SEED`.
- `loom` is used for the commit-section and publication core (ADR 0003), where real atomics
  are involved.

## Alternatives considered

- **Kill-the-process tests on a real filesystem:** realistic, but slow, non-deterministic and
  dependent on the filesystem. Can be added later as a smoke test.
- **Fail points (`fail` crate) only:** injects errors but does not model lost unsynced data.

## Consequences

- Engine code must not call `std::fs` or spawn threads directly. Reviews check this, and a
  clippy `disallowed_methods` lint enforces it.
- `SimVfs` is a meaningful amount of code. It is built minimally in Phase 1 and extended only
  when a phase needs it.
