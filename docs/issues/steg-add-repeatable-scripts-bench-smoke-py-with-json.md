---
id: ISS-steg
title: "Add repeatable scripts/bench-smoke.py with JSON baseline diff"
status: planned
priority: P2
milestone: MS-0037
depends: []
created: 2026-12-14
---

# ISS-steg — Add repeatable scripts/bench-smoke.py with JSON baseline diff

## Goal

Comparing release performance against a pre-milestone baseline during `MS-0029` required an ad-hoc
scratch script over `oltp-embedded`, `fts-probe`, `eshop-analytics`, and `rizzdb-sqlbench`, which
delayed catching the SQL fast-path regression fixed in `ISS-sxar` until milestone closeout. Add a
repeatable in-repo `scripts/bench-smoke.py` supporting `--save-baseline <path>` and
`--compare <path>` JSON diffs with `<= 10%` regression highlighting, checked by
`scripts/check-scripts.py`.

The suites themselves belong in the repository (from the MS-0032 suggestion triage): every A/B
of MS-0032 recreated the `rizzdb-sqlbench` schema, data generator and plans by hand, including
a JSON + full-text dataset (`attrs JSON` with a bitmap index, `FULLTEXT (title)`) that no
tracked plan has. When this closes, they live under `crates/rizzdb-bench/` and
`bench-smoke.py` runs them; a DML plan runs on a fresh copy of the database (`--copy-dir` or
equivalent) so repeats do not mutate shared state; and `rizzdb-sqlbench` returns the rows of
`EXPLAIN` / `EXPLAIN ANALYZE` so a plan choice can be scripted.
