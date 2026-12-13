---
id: ISS-kfde
title: "Trim slow profile.ci tests to bring warm pre-push back under 75s budget"
status: planned
priority: P2
milestone: MS-0030
depends: []
created: 2026-12-13
---

# ISS-kfde — Trim slow profile.ci tests to bring warm pre-push back under 75s budget

## Goal

Warm `scripts/check-closeout.py --pre-push` currently takes ~94 s against the target budget of
<= 75 s, with 18 tests in `[profile.ci]` exceeding 1.0 s (mostly `rizzdb-demo-shop::suite` and
`rizzdb::suite` tests taking 1.2–1.7 s each), slowing down every edit-verify-push cycle.

Trim oversized test fixtures, split combined tests, or move heavy stress/oracle checks to
`tests/diff` or `tests/slow` (per `docs/testing.md`) so zero `[profile.ci]` tests exceed 1.0 s
and warm `--pre-push` finishes in `<= 65 s` on a 2-vCPU cloud devbox.
