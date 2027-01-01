# ADR-0041 — Acyclic workspace crate layering enforced statically

- **Status:** accepted
- **Created:** 2026-11-26
- **Related:** [ADR-0019](0019-lock-hold-invariant.md), [ADR-0029](0029-ordered-secondary-indexes-as-table-trees.md), [ADR-0035](0035-resident-projections-retired.md), [ADR-0050](0050-minimal-runtime-dependency-surface-and-optional.md), [ADR-0079](0079-one-logical-plan-algebra-staged-optimizer-and.md), [ADR-0116](0116-zerocopy-binary-layouts-and-panic-free-trust.md), [ADR-0117](0117-two-tier-no-std-crate-boundary-for-wire-kernels.md)

## Context

Growing the engine inside a single transaction crate coupled storage, concurrency primitives,
secondary indexes, and query callers together, making subsystem tests slow and allowing internal
invariants (commit-section locking, publication protocols, low-level wire decoders) to leak upward.
Splitting the workspace into focused crates requires a mechanical boundary so layering does not
erode over time.

## Decision

Organize production code as a strict, acyclic crate DAG enforced statically by `cargo xtask
check-disallowed` against `WORKSPACE_DAG`:

- **Layered separation:** Pure wire decoders (`rizzdb-wire`), data model and memory primitives
  (`rizzdb-core`), durability/VFS (`rizzdb-log`), concurrency/lock-rank foundation (`rizzdb-sync`),
  LSM and derived-index engines (`rizzdb-lsm`, `rizzdb-store`, `rizzdb-index`, `rizzdb-seg`),
  transactions (`rizzdb-txn`), SQL frontend/functions/execution (`rizzdb-sql`, `rizzdb-funcs`,
  `rizzdb-exec`, `rizzdb-query`), and embedded/server entrypoints (`rizzdb`, `rizzdb-server`) each
  own a narrow dependency set.
- **Static boundary gates:** `cargo xtask check-disallowed` validates every direct normal, dev, and
  build edge from `cargo metadata` against `WORKSPACE_DAG`, restricts `#[doc(hidden)]`
  cross-crate internals and `rizzdb_txn::locks` re-exports from leaking to higher layers, and keeps
  test-only features out of production dependency trees.

## Alternatives considered

- **Monolithic engine crate:** Keeps `pub(crate)` privacy simple, but prevents independent unit and
  `loom` verification of wire, storage, sync, index, and SQL crates and slows incremental builds.
- **Convention-only crate boundaries without static checks:** Inevitably drifts as new features
  pull convenience edges across layers or expose internal synchronization helpers upward.

## Consequences

- Each core layer builds and tests in isolation (including `#![no_std]` tiers per
  [ADR-0117](0117-two-tier-no-std-crate-boundary-for-wire-kernels.md) and `loom` models in
  `rizzdb-sync` / `rizzdb-index`).
- Adding an intentional crate edge requires an explicit `WORKSPACE_DAG` update reviewed alongside
  the code change.

*Current specification:* [Crates, Errors & Static Gates](../internals/crates-and-errors.md).
