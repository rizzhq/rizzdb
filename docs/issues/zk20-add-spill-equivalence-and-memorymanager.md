---
id: ISS-zk20
title: "Add spill-equivalence and MemoryManager differential oracle for rizzdb-exec"
status: done
priority: P1
milestone: MS-0033
depends: []
created: 2026-12-19
closed: 2026-12-19
---

# ISS-zk20 — Add spill-equivalence and MemoryManager differential oracle for rizzdb-exec

## Goal

`rizzdb-exec` (introduced in `MS-0038` and extended with spilling sort, aggregate, distinct, and
Grace hash join operators in `MS-0041`) currently has a single unit test module (`src/tests.rs`)
and no dedicated differential oracle asserting that spilling execution matches in-memory execution.

When this closes: a seeded `rizzdb-exec` / `rizzdb-query` differential oracle runs randomized SQL
queries exercising `ORDER BY`, `GROUP BY`, `DISTINCT`, `JOIN` (inner/left/multi-way), wide rows,
and out-of-row `.blb` values twice — once with a generous `MemoryManager` budget (all in-memory)
and once with a tight budget that forces every spilling operator to spill — and asserts:

1. Exact result-set equality (including `NULL` ordering, `DECIMAL` scale, and tie-breaking).
2. Zero leaked spill temporary files after query completion, cancellation, or error.
3. Zero leaked `MemoryManager` reservations (query pool returns to 0 after every statement).

A fast deterministic smoke case runs in `[profile.ci]`, full seeded sweeps run in `tests/diff/`
and `[profile.differentials]`, and failures reproduce from a single `RIZZDB_SEED=`.

## Outcome

- Added shared seeded harness `crates/rizzdb-query/tests/spill_oracle_harness/mod.rs` verifying
  spill-vs-in-memory equivalence and `MemoryManager` accounting (`ADR-0080`, `ADR-0088`,
  `ADR-0089`):
  - Builds seeded multi-table datasets (`t_main`, `t_right`, `t_third`) with `NULL`s, skew,
    negative/fractional `DECIMAL(12, 2)`, wide `TEXT` & `BYTEA` stored out-of-row in `.blb` files
    (`inline_value_threshold = 128`, verified via `SimVfs::list()` after `CHECKPOINT`) across both
    `RowStorage::Lsm` and `RowStorage::Column`.
  - Executes randomized SQL queries across every spilling operator family (`ORDER BY` with
    `NULLS FIRST/LAST` + `LIMIT`/`OFFSET`, `GROUP BY` with `COUNT(DISTINCT)`/`SUM`/`AVG`/`HAVING`,
    `DISTINCT`, `UNION`/`UNION ALL`, 2-way `INNER`/`LEFT` Grace hash `JOIN`, 3-way `JOIN`, and
    combined multi-operator pipelines) twice through `QueryMemoryPool::with_manager(...,
    engine.memory_manager())`: once under a generous 256 MiB pool (asserting `SpillBytes == 0`)
    and once under a tight pool (asserting every core operator family actually spills).
  - Enforces strict zero-allocation row equality (including `NULL` ordering, deterministic
    tie-breaking, and exact `Value::Decimal` scale), zero leaked `QueryMemoryPool` bytes, zero
    leaked `MemoryManager(MemoryClass::Query)` bytes, and zero leftover `query-spill-*` files after
    every statement, after mid-stream cancellation (`with_cancel_flag`), and after runtime
    division-by-zero errors during spilling execution.
- Wired deterministic sub-second CI smoke tests (`0.77 s` column, `0.95 s` row) in
  `crates/rizzdb-query/tests/fast/spill_oracle_smoke.rs` and deep 12-seed sweeps (`12.2 s` in
  `release-checked`) in `crates/rizzdb-query/tests/diff/spill_oracle.rs`, both reproducing any
  failure via `RIZZDB_SEED=<seed>`.

