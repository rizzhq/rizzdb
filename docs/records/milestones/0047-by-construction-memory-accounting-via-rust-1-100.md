---
id: MS-0047
title: "By-construction memory accounting via Rust 1.100 Allocator API, bounded brakes, and drift oracles"
status: planned
created: 2026-12-24
---

# MS-0047 — By-construction memory accounting via Rust 1.100 Allocator API, bounded brakes, and drift oracles

## Goal

Move RizzDB's unified [`MemoryManager`](../../../crates/rizzdb-core/src/memory.rs) (`ADR-0088`)
from voluntary best-effort accounting to **by-construction memory enforcement** across every
$O(N)$ subsystem, eliminating unbounded blind spots without chasing per-byte overhead on small
$O(1)$ / $O(\text{schema})$ allocations ([ADR-0113](../adr/0113-per-collection-rust-1-100-allocator-integration.md)):

- **Close live accounting and default-wiring gaps (`IS-eq89`):** fix `ColumnVec::Array` counting
  as `0 B` in `columns_bytes`, enforce exhaustive `match` in byte estimators, wire
  `QueryMemoryPool::from_manager` by default in `Database::with_engine`, keep `MemoryShares`
  sums `<= total_budget` when `query_memory_limit` is overridden, and bound `read_blob_metered`
  with `reserve_hard`.
- **Rust 1.100 per-collection `Allocator` integration (`IS-xmnm`, `IS-s8mr`):** upgrade the
  workspace toolchain from Rust `1.99.1` to `1.100.x`, add one audited `unsafe impl Allocator`
  module in `rizzdb-core` (`AccountingAlloc` and private `BoundedAlloc`), expose safe
  fallible-only `TrackedBuf` and `TrackedVec<T>` wrappers (so OOM returns `Result` / triggers
  spill and never aborts via infallible `Vec::push`), and migrate large flat buffers across
  `BlockCache`, `BoundedDecodeSink`, `read_blob`, WAL/flush/compaction/spill, `pgwire`, and
  `rizzdb-exec` blocking operators while removing `Option<MemoryManager>` / `Option<MemorySlot>`
  from production constructors.
- **Brakes for every memory class (`IS-cprc`):** add `MemoryGuard::try_grow` and lock-free
  `MemoryManager::register_consumer(class) -> ConsumerGuard` (`fair_budget()`), drive `TxnSpill`
  from shared-share `try_grow` + `fair_budget`, scale `MaintenanceRecovery` chunk/cluster sizing
  to concurrent consumers, and rename unconditional `reserve_tracked` to `reserve_mandatory`.
- **Third-party allocating crates (`IS-qzbw`, `IS-p090`):** keep `roaring` and `rustls` as
  upstream dependencies wrapped in `CountingAlloc`-calibrated RAII guards (no forks), and
  replace `serde_json::Value` DOM parsing in `rizzdb-core` with a pure-Rust zero-copy streaming
  extractor (`O(depth)` heap) and `TrackedVec`-backed flat tape verified against `serde_json`
  via a differential oracle and fuzz target.
- **Static and runtime enforcement (`IS-dncb`, `IS-knzh`):** enforce rules via `clippy.toml`
  (`MemoryManager::unlimited`, `reserve_mandatory`) and default-on allowlist-exempt rules in
  `cargo xtask check-disallowed` (requiring `Tracked*` or `// mem-bounded: <reason>` on data-path
  struct collection fields and forbidding `_ =>` wildcards in `*_bytes` estimators), backed by an
  exhaustive `DataType` × workload `N`-vs-`4N` Drift Coverage Oracle (`CountingAlloc` vs.
  `MemoryManager`), multi-client concurrency pressure tests, and an optional `rizzdb-server`
  `rizzdb_memory_untracked_bytes` metric / soft admission ceiling.

Exit criteria and a protocol are set with the user before the milestone becomes active.
