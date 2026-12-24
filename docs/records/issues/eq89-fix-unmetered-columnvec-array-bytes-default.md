---
id: IS-eq89
title: "Fix unmetered ColumnVec::Array bytes, default QueryMemoryPool wiring, and bounded read_blob"
status: planned
priority: P0
milestone: MS-0047
depends: []
created: 2026-12-24
adrs: [ADR-0113]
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
