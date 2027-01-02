# RizzDB Engine Internals

Want to *use* RizzDB in an application? Head to the [User Documentation](../user/README.md).

Engine internals are documented in two complementary layers:

1. **Living specifications (`docs/internals/`)** — the current single source of truth for how each
   subsystem works today (mental models, diagrams, invariants, formats, bounds, and verification).
   Updated in place whenever the engine changes.
2. **Architecture Decision Records ([`docs/adr/`](../adr/README.md))** — concise, immutable
   records of foundational, hard-to-reverse architectural decisions explaining *why* a design was
   chosen over alternatives.

## Reading & Writing Living Specifications

Each subsystem specification is structured for **progressive disclosure** so both human readers and
coding agents can orient quickly without sacrificing precision:

1. **At a Glance** — a plain-English mental model, 1–2 Mermaid flow/lifecycle diagrams, the
   non-negotiable **Core Invariants**, and a compact **Code Map** table (`Crate`, `Layer Role`,
   `Key Entry Points`).
2. **Structured Subsystem Sections** — concise narrative prose paired with scannable reference
   tables for formats, record kinds, defaults, and behaviors.
3. **Collapsible Deep-Dive Blocks (`<details>`)** — exact wire layouts, byte encodings, and
   low-level edge cases kept out of the main reading flow while remaining searchable and
   machine-verified in the same file.

`cargo xtask check-disallowed` verifies every cited source/config/workflow link (including backtick
symbol labels on `.rs` links), every qualified Rust symbol (`<Type>::<member>`,
`<Type>::{<a>, <b>}`, `<mod>::<item>`) against the workspace AST, and enforces a 450-line content
cap (excluding blank lines and `mermaid` diagram blocks).

## Architecture & Subsystem Specifications

| Guide | What It Covers |
| --- | --- |
| **[Architecture](architecture.md)** | End-to-end request/data flow, core invariants, and the acyclic crate DAG |
| **[Storage & WAL](storage-and-wal.md)** | Row and column `.run` formats, encodings, `RZ*` headers, logical WAL, manifest edit log, checkpoints, `.blb` blobs, online backup, bulk load, scrubbing, and offline `verify` |
| **[MVCC & Transactions](mvcc-and-transactions.md)** | Commit sequencer, group commit and watermarks, Snapshot Isolation + FCW, `SnapshotRegistry` horizons, lock ranks, `RowLockTable`, chunked large txns, `WriteOverlay`, transactional DDL, and `GucStack` |
| **[Indexes & Derived Segments](indexes-and-segments.md)** | Primary keys, ordered secondary indexes (partial & expression), `SegmentedIndexStore` `.seg` lifecycle, bitmap/facet indexes, JSON path bitmaps, and BM25 full-text search |
| **[Memory & I/O](memory-and-io.md)** | `MemoryManager`, `SharedMemoryLedger`, `MemoryArbitrator` physical slabs, `SizeClassSlabCache`, Rust 1.100 `Allocator` wrappers and drift verification, `FilePool`, `Vfs`/`SimVfs`/`IoBatch` (`io_uring`), and cgroup auto-sizing |
| **[SQL & Type System](sql-and-types.md)** | Layered SQL dialect, logical/physical types (`Decimal`, `Time`/`Interval`, `Timestamptz`, `Uuid`, `Jsonb`, `ArrayVal`, `ENUM`), embedded IANA TZDB, frontend limits, `SqlBinder`/`SlotId` IR/`TypeCoercer`, `SqlSession`, and virtual `pg_catalog` |
| **[Query Execution](query-execution.md)** | Columnar `Batch`, unified relational algebra, staged optimizer, JSONB path statistics, push pipelines, streaming row cursors, `QueryCtx` budgets/cancellation, spilling operators, plan caches, and `EXPLAIN` |
| **[Server & Security](server-and-security.md)** | Event-driven `rizzdb-server`, `pgwire` v3.0 framing and resumable portals, `SCRAM-SHA-256-PLUS` and TLS, pre-auth isolation, read-only perimeter, trust boundaries, and two-phase `SIGTERM` drain |
| **[Crates, Errors & Static Gates](crates-and-errors.md)** | Crate layering and re-export rules, two-tier `#![no_std]` boundaries, minimal dependencies, `unsafe` policy, zerocopy layouts, typed errors and single-authority SQLSTATE, compact 32-byte `Error`, and `cargo-kani` / `xtask` gates |

## Verification & Contributing

- **[Testing & Verification](testing.md)** — verification pyramid, deterministic simulation
  (`SimVfs`/`SimClock`), oracles, differentials, fuzzing, concurrency models (`loom`/`shuttle`),
  and local test commands.
- **[Local Build & Verification](contributing.md)** — toolchain requirements and local build/check
  commands (see [`CONTRIBUTING.md`](../../CONTRIBUTING.md) for contribution and security policy).
- **[Architecture Decision Records](../adr/README.md)** — lasting engine design decisions.
