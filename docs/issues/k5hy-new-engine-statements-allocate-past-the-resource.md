---
id: ISS-k5hy
title: "New engine: statements allocate past the resource oracle's memory cap"
status: planned
priority: P0
milestone: MS-0038
depends: []
created: 2026-12-16
---

# ISS-k5hy — New engine: statements allocate past the resource oracle's memory cap

## Goal

The resource oracle of MS-0037 (`crates/rizzdb-bench/tests/resource`, nightly `full`) fails
with 96 findings: statements on the new engine allocate past the oracle's 48 MiB heap cap
instead of failing with `MemoryBudgetExceeded`. It has failed in every nightly since the new
engine took subqueries, set operations and CTEs (first red at `2ecfb4d`); the failures went
unnoticed because no session watched `nightly.yml`.

Shapes in the findings (seed `6261427187290780680`):

- wide rows under a scan with a `LIKE` filter, `max`/`min` over wide text, `GROUP BY` of wide
  text (`SELECT id FROM fat WHERE id > 6 AND v LIKE '%z%'`);
- cross joins, with and without a sort under a limit (`SELECT count(*) FROM t a, t b, t c`,
  `SELECT a.s, b.s FROM t a, t b ORDER BY a.s, b.s DESC LIMIT 1`);
- `string_agg` over a large generated input.

Reproduce one case: `RIZZDB_SEED=6261427187290780680 RIZZDB_RESOURCE_CASE=1 cargo nextest run
--cargo-profile release-checked -p rizzdb-bench --test resource`.

Done when the oracle passes on every seed it runs, each statement either finishing under the
cap or failing with the memory error, and the operators that held unreserved memory reserve
it before allocating (ADR-0080).
