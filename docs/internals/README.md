# RizzDB Engine Internals

Want to *use* RizzDB in an application? Head to the [User Documentation](../user/README.md).

Engine internals are documented in two complementary layers:

1. **Living specifications (`docs/internals/`)** — the current single source of truth for how each
   subsystem works today (formats, invariants, state machines, bounds, and verification). Updated
   in place whenever the engine changes; `cargo xtask check-disallowed` verifies every cited
   source/config/workflow link (including backtick symbol labels on `.rs` links) and every qualified
   Rust symbol (`<Type>::<member>`, `<Type>::{<a>, <b>}`, `<mod>::<item>`) against the workspace AST.
2. **Architecture Decision Records ([`docs/adr/`](../adr/README.md))** — concise, immutable
   records of foundational, hard-to-reverse architectural decisions explaining *why* a design was
   chosen over alternatives.

## Architecture & Subsystem Specifications

- **[Architecture](architecture.md)** — high-level map of core invariants, the acyclic crate DAG,
  and how the subsystems fit together.
- **[Storage & WAL](storage-and-wal.md)** — row and column `.run` formats, encodings, `RZ*` magic
  headers, logical WAL, manifest edit log, checkpoints, out-of-row `.blb` blobs, online backup,
  bulk load, consistency scrubbing, and offline `verify`.
- **[MVCC & Transactions](mvcc-and-transactions.md)** — commit sequencer, group commit and
  watermarks, Snapshot Isolation + FCW, `SnapshotRegistry` two horizons, lock-hold invariant,
  `RowLockTable`, chunked large transactions, `WriteOverlay`, transactional DDL, catalog WAL
  evolution, and `GucStack`.
- **[Indexes & Derived Segments](indexes-and-segments.md)** — primary keys, ordered secondary
  indexes (partial & expression), `SegmentedIndexStore` `.seg` lifecycle, bitmap/facet indexes,
  JSON path bitmaps, and BM25 full-text search.
- **[Memory & I/O](memory-and-io.md)** — `MemoryManager`, `SharedMemoryLedger`, `MemoryArbitrator`
  physical slabs, `SizeClassSlabCache`, Rust 1.100 `Allocator` wrappers and drift verification,
  `FilePool`, `Vfs`/`SimVfs`/`IoBatch` (`io_uring`), and cgroup auto-sizing.
- **[SQL & Type System](sql-and-types.md)** — layered SQL dialect, logical/physical types
  (`Decimal`, `Time`/`Interval`, `Timestamptz`, `Uuid`, `Jsonb`, `ArrayVal`, `ENUM`), embedded
  IANA TZDB, frontend limits, `SqlBinder`/`SlotId` IR/`TypeCoercer`, `SqlSession`, and virtual
  `pg_catalog`.
- **[Query Execution](query-execution.md)** — columnar `Batch`, unified relational algebra,
  staged optimizer, JSONB path statistics, push pipelines, streaming row cursors, `QueryCtx`
  budgets/cancellation, spilling operators, plan caches, and `EXPLAIN`.
- **[Server & Security](server-and-security.md)** — event-driven `rizzdb-server`, `pgwire` v3.0
  framing and resumable portals, `SCRAM-SHA-256-PLUS` and TLS, pre-auth isolation, read-only
  perimeter, trust boundaries, and two-phase `SIGTERM` drain.
- **[Crates, Errors & Static Gates](crates-and-errors.md)** — crate layering and re-export rules,
  two-tier `#![no_std]` boundaries, minimal dependencies, `unsafe` policy, zerocopy layouts, typed
  errors and single-authority SQLSTATE, compact 32-byte `Error`, and `cargo-kani` / `xtask` gates.

## Verification & Contributing

- **[Testing & Verification](testing.md)** — deterministic simulation (`SimVfs`/`SimClock`),
  oracles, differentials, fuzzing, concurrency models (`loom`/`shuttle`), and local test commands.
- **[Contributing](contributing.md)** — how RizzDB is developed, what feedback is most helpful, and
  how to build and run the verification suite locally.
- **[Architecture Decision Records](../adr/README.md)** — lasting engine design decisions.
