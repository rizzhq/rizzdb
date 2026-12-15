---
id: ISS-wvtt
title: "Push CI checks the cfg-gated builds and a short pg-compat and orm-compat smoke"
status: planned
priority: P1
milestone: MS-0037
depends: []
created: 2026-12-15
---

# ISS-wvtt — Push CI checks the cfg-gated builds and a short pg-compat and orm-compat smoke

## Goal

During MS-0032, three regressions passed every local and push-CI check and were found only by
`nightly.yml`, one to two runs later: the `--cfg loom` build of `rizzdb-txn` broke when
`CatalogEntry.def` became `Arc<TableDef>`; decimal products returned wrong scales in the
`pg-compat` TPC-H queries; and a portal shape check failed four SQLAlchemy numeric tests in
`orm-compat`. Earlier, the `rizzdb-sqlbench` bin test `query_memory_limit_enforces_pool_cap_during_plan_execution`
also ran only in nightly. When this closes, push `ci.yml` (and `scripts/check-closeout.py
--pre-push`) runs `cargo check --cfg loom` and `--cfg shuttle` of their crates, the
`rizzdb-bench` bin-target unit tests, and a short `pg-compat` and `orm-compat` smoke, within the
push time budget.
