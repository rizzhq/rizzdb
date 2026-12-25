---
id: IS-eq89
title: "Fix unmetered ColumnVec::Array bytes, default QueryMemoryPool wiring, and bounded read_blob"
status: done
priority: P0
milestone: MS-0047
depends: []
created: 2026-12-24
adrs: [ADR-0113]
closed: 2026-12-25
---

# IS-eq89 — Fix unmetered ColumnVec::Array bytes, default QueryMemoryPool wiring, and bounded read_blob

## Goal

Close three immediate resource-bound defects discovered in the unified memory accounting layer:

1. **`ColumnVec::Array` counted as `0 B`:** `rizzdb_core::query_memory::columns_bytes` matches
   `ColumnVec::{Text, Dict, Json, Bytes}` and falls through to `_ => 0`, silently ignoring all
   heap bytes of `ColumnVec::Array` (as well as undercounting `Int128` at 8 B instead of 16 B).
   Any query materializing or streaming `Array` columns can exceed `QueryMemoryPool` completely
   unmetered. Replace the `_ => 0` wildcard with an exhaustive match covering every `ColumnVec`
   variant (and `value_bytes` over every `Value` variant) so future types fail to compile unless
   accounted.
2. **Embedded `Database::create()` runs unmetered by default, and `query_memory_limit` overrides
   can push share sums past `total_budget`:** `Database::with_engine` only constructs
   `QueryMemoryPool` when `DatabaseConfig::query_memory_limit` is `Some(...)`, leaving default
   embedded databases completely unmetered even though `LsmConfig::default().memory_budget`
   allocates a `MemoryClass::Query` share. Wire `QueryMemoryPool::from_manager` by default when
   `query_memory_limit` is unset (preserving explicit opt-out if needed), align
   `rizzdb-server`'s `DEFAULT_QUERY_MEMORY_LIMIT` with `memory_budget`, and ensure
   `DatabaseConfig::to_engine_config` never sets `MemoryShares` whose sum exceeds `total_budget`.
3. **Unbounded `read_blob_metered`:** `crates/rizzdb-log/src/blob.rs` currently calls
   unconditional `reserve_tracked(MemoryClass::Query, need)` instead of `reserve_hard`, allowing
   large out-of-row blob decodes to bypass both the `Query` share and global `total_budget`.
   Switch `read_blob_metered` to `reserve_hard` so oversized blob reads fail cleanly with
   `Error::MemoryBudgetExceeded`.

When closed, `Array` columns are accurately metered in `columns_bytes` / `batch_bytes` /
`estimate_result_set_bytes`, default `Database::create()` enforces its `Query` share out of the
box, share sums stay `<= total_budget`, and `read_blob_metered` enforces hard bounds with
targeted regression tests.

## Behavior

- `Value::heap_bytes(&self)` (in `rizzdb-core/src/value.rs`, honoring `ADR-0026`) and
  `columns_bytes` (in `rizzdb-core/src/query_memory.rs`) match exhaustively over all `Value` and
  `ColumnVec` variants with zero `_ =>` wildcards, accounting `ColumnVec::Array` payload bytes
  (`ArrayVal::byte_len() + VALUE_OVERHEAD`) and `ColumnVec::Int128` at `16 B` per element.
- `MemoryShares::from_budget_with_query(total_budget, query_limit)` guarantees
  `shares.total() <= total_budget` for every input by clamping `query` to `total_budget` and
  proportionally scaling the other six shares when `query` exceeds its default `2/16` slice.
- `DatabaseConfig::to_engine_config` never produces `MemoryShares` whose sum exceeds
  `cfg.lsm.memory_budget` (raising `memory_budget` when `memory_budget` was unset and
  `query_memory_limit` exceeds the default `Query` share, and rebalancing via
  `from_budget_with_query` when `memory_budget` is explicitly pinned).
- `Database::with_engine` wires `QueryMemoryPool::from_manager` by default whenever
  `query_memory_limit` is `None` and the engine `Query` share is finite (setting
  `memory_budget: Some(u64::MAX)` opts out to unbounded).
- `rizzdb-server` aligns `DEFAULT_QUERY_MEMORY_LIMIT` (`32 MiB`) with default `memory_budget`'s
  `Query` share, reconciles `ServerConfig::query_memory_limit` with `db.query_memory_pool()` by
  taking the tighter limit, and adds `--memory-budget-mb <n>` on the CLI.
- `read_blob_metered` in `rizzdb-log/src/blob.rs` uses `MemoryManager::reserve_hard` on
  `MemoryClass::Query`, returning `Error::MemoryBudgetExceeded` when a blob exceeds the remaining
  `Query` share or global `total_budget`.

## Tests

- Unit tests in `rizzdb-core` covering `columns_bytes` for every `ColumnVec` variant (explicitly
  verifying `Array` heap payload and `Int128` 16 B element sizing), `Value::heap_bytes`, and
  `MemoryShares::from_budget_with_query` invariants (`total() <= total_budget`).
- Unit tests in `rizzdb-log` verifying `read_blob_metered` returns `Error::MemoryBudgetExceeded`
  both under `fail_allocations` and when `bref.len` exceeds the `Query` share or remaining global
  budget, and releases the guard on drop/error.
- Embedded + `pgwire` tests in `rizzdb`, `rizzdb-query`, and `rizzdb-server` verifying:
  1. `Database::create()` / `Database::in_memory()` enforces its default `Query` share out of the
     box and rejects huge `Array` query materializations with `MemoryBudgetExceeded` (both `Row`
     and `Column` storage).
  2. `DatabaseConfig` with explicit `memory_budget` + `query_memory_limit` keeps
     `shares.total() <= total_budget`, and `query_memory_limit` without `memory_budget` keeps
     `shares.total() <= total_budget` while granting the requested limit.
  3. `Server::start` aligns `DEFAULT_QUERY_MEMORY_LIMIT` and applies tighter
     `ServerConfig::query_memory_limit` caps over `pgwire`.

## Outcome

Delivered as specified (gate: local `scripts/check-closeout.py --pre-push`, push `ci.yml` queued):

- Replaced `_ => 0` wildcards in `columns_bytes` (`crates/rizzdb-core/src/query_memory.rs`),
  `value_bytes` via exhaustive `Value::heap_bytes` (`crates/rizzdb-core/src/value.rs`, honoring
  `ADR-0026`), and `evolved_default_bytes` (`crates/rizzdb-core/src/schema.rs`). `ColumnVec::Array`
  now meters `ArrayVal::byte_len() + VALUE_OVERHEAD` and `ColumnVec::Int128` meters `16 B` per
  element without double-counting the 16 B slice pointer already inside `VALUE_OVERHEAD`.
- Added `MemoryShares::from_budget_with_query` (capping `query` at `3/4` of `total_budget` and
  scaling remaining shares proportionally so `shares.total() <= total_budget` without starving
  caches/write buffers) and wired `DatabaseConfig::to_engine_config` + `Database::with_engine` so
  default `Database::create()` / `Database::in_memory()` enforces `QueryMemoryPool::from_manager`
  out of the box.
- Aligned `rizzdb-server::DEFAULT_QUERY_MEMORY_LIMIT` (`32 MiB`) with default `memory_budget`'s
  `Query` share, reconciled `Server::start` / `fuzz_pgwire_bytes` by taking the tighter pool cap,
  added `--memory-budget-mb <n>` to `rizzdb-server`, and aligned `rizzdb-demo-shop`'s unified
  `memory_budget` (`256 MiB` alongside `128 MiB` `QUERY_MEMORY_LIMIT`).
- Switched `read_blob_metered` (`crates/rizzdb-log/src/blob.rs`) to `MemoryManager::reserve_hard`.
- Added regression tests covering exhaustive `columns_bytes`, `from_budget_with_query`, hard-cap
  `read_blob_metered`, default `Database::in_memory()` wiring, and `Array` metering over both
  embedded (`Row` and `Column` storage) and `pgwire` (`SQLSTATE 53200`).


