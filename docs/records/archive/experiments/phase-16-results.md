# Phase 16 results

Measurements and campaign of Phase 16 ([spec](../phases/phase-16-schema-evolution.md), work
item 5), from release and `release-checked` binaries of commit `a23d0da` built in a separate
worktree after its definition of done (and the `RIZZDB_STORAGE=column` suite, 837/837), one run
at a time with no build running (2026-11-14). The first measurement of criterion 4 is the first
of the three runs below (no estimate missed, so no separate first round was needed).

**Machine:** 4 cores (x86_64), 15 GB RAM, Linux 6.18 in a cloud VM.

## Summary

| Criterion | Target | Measured (3 runs) | Estimate | Verdict |
| --- | --- | --- | --- | --- |
| 4: `DROP COLUMN payload` and a rewrite, row-tree bytes after / before (1 M rows) | LSM ≤ 0.95, column ≤ 0.75 | LSM **0.832**, column **0.489** in every run; 0 payload values left of ≈ 500 000 before | LSM ≈ 0.84, column ≈ 0.55 | **Met** |
| 6: crash loop `--storage column --iterations 20`, seeds 1–3 (`release-checked`) | 20/20 | **60/60** at the acknowledged commit | — | **Met** |
| 6: crash at every operation of DDL (SimVfs, LSM and column) | every recovery | every operation (definition of done) | — | **Met** |
| 7: latency 60 s `--storage column`, three runs | unchanged; holds ≤ 1 ms, `commit()` p99 ≤ 5 ms | holds ≤ 64 µs; `commit()` p99 **187–250 µs** (Phase 15: 177–225 µs) | no change | **Met** |
| 2, 3, 5, 7: differentials, read paths, representations, work bound | pass | definition of done at `a23d0da` (837 tests; with `RIZZDB_LSM_TINY=1` and `RIZZDB_STORAGE=column`) | — | **Met** |

## Criterion 4: data removal

`rizzdb-experiment drop-column --rows 1000000 --runs 3` (seeds 1–3; the L1 table; the same
settled rewrite — flushing checkpoint, GC, storage settled, `lsm_compact_all`, checkpoint —
before and after the drop; stored puts read back with no engine running):

| Seed | LSM row-tree bytes before → after | Column before → after | Puts with a payload before / after | Rewrite time LSM / column |
| --- | --- | --- | --- | --- |
| 1 | 71.88 → 59.80 MB (0.832) | 23.98 → 11.72 MB (0.489) | 500 121 / 0 | 1.00 / 1.43 s |
| 2 | 71.85 → 59.80 MB (0.832) | 23.95 → 11.71 MB (0.489) | 499 202 / 0 | 1.03 / 1.44 s |
| 3 | 71.86 → 59.80 MB (0.832) | 23.96 → 11.72 MB (0.489) | 499 457 / 0 | 1.18 / 1.47 s |

The payload (≈ 50 % `Null`, ≈ 25 B of JSON otherwise) is ≈ 17 % of an LSM entry and ≈ 51 % of
a column entry: the column format gains more from a drop, as estimated.

## Criterion 6: crash loop

`rizzdb-experiment crash --storage column --iterations 20 --seed S`, seeds 1–3: every
iteration recovered at the acknowledged commit (1 675–1 858 commits and 46–51 checkpoints per
seed), unchanged from Phase 15 (the loop has no DDL steps: exit 6 amendment, decision log
row 26).

## Criterion 7: latency

`rizzdb-experiment latency --seconds 60 --storage column`: single-row `commit()` p50 / p99 /
p99.9 43.4 / 249.5 / 769.0 µs, 42.5 / 186.9 / 751.1 µs, 42.9 / 224.2 / 813.0 µs; p99.9 holds
Store 32, Authority 64, Projection 1, Index 1, Registry 32, Subscription 8–32, Lsm 2 µs. The
read paths' conform step costs nothing measurable on a table without schema changes (the
no-copy path), as estimated.
