---
id: ISS-zk20
title: "Add spill-equivalence and MemoryManager differential oracle for rizzdb-exec"
status: planned
priority: P1
milestone: MS-0033
depends: []
created: 2026-12-19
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
