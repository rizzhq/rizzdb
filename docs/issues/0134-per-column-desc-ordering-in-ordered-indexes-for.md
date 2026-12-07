---
id: ISS-0134
title: "Per-column DESC ordering in ordered indexes for mixed-direction ORDER BY LIMIT pushdown"
status: done
priority: P1
milestone: MS-0014
depends: []
created: 2026-12-07
closed: 2026-12-07
adrs: [ADR-0025, ADR-0029]
---

# ISS-0134 — Per-column DESC ordering in ordered indexes for mixed-direction ORDER BY LIMIT pushdown

## Goal

- In the 2026-12-07 audit ([perf-audit-2026-12.md](../experiments/perf-audit-2026-12.md), Probe B)
  and MS-0013 (`eshop-crossdb-results.md`), `catalog_filter` (`WHERE category_id = $1 AND brand = $2
  AND in_stock = 1 ORDER BY rating DESC, id ASC LIMIT 20`) takes `1.38 ms` on RizzDB vs `0.38 ms`
  on PostgreSQL 16 (3.7× slower) and `0.79 ms` on MySQL 8.4 (1.8× slower).
- Root cause: `crates/rizzdb-query/src/plan.rs` (`keep_of`) rejects mixed `ASC`/`DESC` sort orders
  (`order.iter().any(|(_, o)| *o != first)`), returning `IndexKeep::All` because ordered index
  definitions cannot encode per-column `DESC` keys (bitwise-inverted sort bytes).
- Reference: `refs/mysql/sql/range_optimizer/range_optimizer.cc`, `refs/postgres/src/backend/access/nbtree/`.
- When closed: `CREATE INDEX ... USING ORDERED (col1 ASC, col2 DESC, ...)` stores per-column sort
  direction in index metadata and key encoding; `keep_of` pushes down matching forward or fully
  inverted mixed-direction `ORDER BY ... LIMIT` scans; `catalog_filter` reaches PostgreSQL parity.

## Outcome

- Added per-column `desc: Vec<bool>` to `IndexKind::Ordered` (`crates/rizzdb-core/src/schema.rs`)
  with backwards-compatible WAL catalog encoding (`crates/rizzdb-log/src/codec.rs`: existing tag `2`
  preserved for all-ASC indexes; tag `4` with `desc_mask: u16` for indexes with any `DESC` column).
- Implemented prefix-free bitwise-inverted (`!b`) component encoding and XOR-flipped decoding in
  `crates/rizzdb-core/src/key.rs` for all key types (including nullable `DESC` NULLs as `0xFF`,
  sorting last in forward `DESC` and first in reverse `ASC`, matching RizzDB's `Order::Desc`), and
  direction-aware range bounds in `crates/rizzdb-core/src/range.rs`.
- Extended SQL `CREATE INDEX` parser (`crates/rizzdb-query/src/sql/parser.rs`) to accept per-column
  optional `ASC`/`DESC` on ordered indexes (rejecting them on `BITMAP`/`FULLTEXT`), threaded through
  `Engine::create_ordered_index_with_desc`.
- Replaced uniform-direction checks in `crates/rizzdb-query/src/plan.rs` (`match_ordered_direction`,
  `keep_of`, `ordered_scan`), `crates/rizzdb-query/src/exec.rs` (`ordered_filter_limit_match`), and
  `crates/rizzdb-query/src/facets.rs` (`walk_sorted`), enabling both forward (`keep=first(N)`) and
  exact reverse (`keep=last(N)`) mixed-direction `ORDER BY ... LIMIT` pushdown.
- **Measured (local release `rizzdb-server`, 50K products):**
  - Probe B `catalog_filter` (`WHERE category_id = $1 AND brand = $2 AND in_stock = 1 ORDER BY
    rating DESC, id ASC LIMIT 20`, ~62 matching rows/group): `EXPLAIN` changed `keep=all` →
    `keep=first(20)`; p50 `1.120 ms → 0.998 ms` (row), `1.032 ms → 0.977 ms` (column).
  - Wider category bucket (`WHERE category_id = $1 AND in_stock = 1 ORDER BY rating DESC, id ASC
    LIMIT 20`, 2,500 matching rows/group): `EXPLAIN` `keep=all` → `keep=first(20)`; p50
    **`4.65 ms → 0.97 ms` (4.8× faster)**.
  - Out-of-benchmark generalization (`WHERE category_id = $1 AND brand = $2 AND in_stock = 1 AND
    rating >= 35 AND rating <= 45 ORDER BY rating ASC, id DESC LIMIT 15`, exact reverse + range on
    `DESC` column): `EXPLAIN` `keep=all` → `keep=last(15)`; p50 `0.902 ms → 0.849 ms` (row),
    `0.886 ms → 0.840 ms` (column).
  - Profiling the remaining ~0.6 ms latency on 20-row pgwire responses (`LIMIT 1` `0.38 ms` vs
    `LIMIT 20` `1.01 ms`) uncovered unbuffered per-message writes on `TcpStream` (`TCP_NODELAY`) in
    `crates/rizzdb/src/server/wire.rs`, which also explains `ISS-0138` (`IN (50)` `2.14 ms`) and will
    be fixed there.

