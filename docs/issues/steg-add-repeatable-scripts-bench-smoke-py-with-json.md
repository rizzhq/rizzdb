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
