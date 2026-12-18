---
id: ISS-25bb
title: "Larger-than-memory nightly oracle"
status: done
priority: P1
milestone: MS-0041
depends: [ISS-eb22]
created: 2026-12-15
closed: 2026-12-18
---

# ISS-25bb — Larger-than-memory nightly oracle

## Goal

No test or benchmark runs the engine on data larger than its memory budget. Add a nightly run with a 64 MiB budget over several GiB of table, bitmap, JSON and full-text data covering load, OLTP, search and analytics; it passes with no crash and a bounded peak resident size.

## Outcome

- Added the larger-than-memory oracle harness [`crates/rizzdb-bench/src/ltm_oracle.rs`](../../crates/rizzdb-bench/src/ltm_oracle.rs) and `rizzdb-memory ltm-oracle` subcommand (`crates/rizzdb-bench/src/bin/memory.rs`) covering a `64 MiB` unified `MemoryManager` budget over `>= 2,048 MiB` (`32x` budget) of row-primary LSM (`items` with `10 KiB` out-of-row `.blb` values), column-primary LSM (`orders`), all five secondary index families (ordered, bitmap/facet with bands, JSON bitmap, full-text BM25), OLTP mutations + PK/blob lookups, search/facets, spilling analytics (`ORDER BY` external sort, `GROUP BY` hash aggregate, `SELECT DISTINCT`, and `INNER JOIN` Grace hash join), and clean reopen with zero derived index rebuilds.
- Fixed a real spill bug exposed by the oracle in `crates/rizzdb-exec/src/aggregate.rs` (`fold_kernel` now returns `KernelOutcome::Spill` when `Aggregator::finish()` trips the spillable `Meter` on sparse integer `GROUP BY`) and added a regression test `sparse_int_group_by_spills_when_finish_exceeds_budget` in `crates/rizzdb-query/tests/fast/sql/spill.rs`.
- Wired the dedicated `ltm-oracle` release job (`--budget-mib 64 --data-mib 2048 --max-rss-multiple 2.5`) into `.github/workflows/nightly.yml`, documented it in `docs/testing.md`, and added a fast CI smoke test `ltm_oracle_smoke` in `crates/rizzdb-bench/tests/fast.rs`.
- Verified locally on the full `64 MiB` / `2,048 MiB` release run: `2,059.7 MiB` logical data (`32.18x` budget, `1,913.0 MiB` on disk), peak RSS `77.3 MiB` (`1.21x` budget), peak live heap `34.6 MiB`, all 4 operators spilled (`sort` 34.1 MiB, `aggregate` 11.0 MiB, `distinct` 33.6 MiB, `hash_join` 42.7 MiB), `12,804` cache evictions, `0` reopen rebuilds, `42.3 s` wall time; also passed independent diff review (fixed `LsmConfig::standard()` under `RIZZDB_LSM_TINY=1`, lookup floors/smoke sizing, unsigned modulo, and BM25/pool assertions), `scripts/check-scripts.py`, `scripts/check-closeout.py --pre-push` (14/14, 1,551 workspace CI + 10 bench fast tests), and `scripts/check-bench-plain.py` (13/13 `testing: off`).
