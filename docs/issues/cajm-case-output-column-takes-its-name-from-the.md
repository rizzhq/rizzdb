---
id: ISS-cajm
title: "CASE output column takes its name from the branches as PostgreSQL does"
status: planned
priority: P1
milestone: MS-0034
depends: []
created: 2026-12-15
---

# ISS-cajm — CASE output column takes its name from the branches as PostgreSQL does

## Goal

Review `docs/reviews/2026-12-15-claude.md` finding 10: `SELECT id, CASE ... ELSE id END FROM f
ORDER BY id` — PostgreSQL names the CASE column `id` (from its last branch) and rejects the
`ORDER BY` as ambiguous; RizzDB names it `case` and returns rows. When it closes, the output
name follows PostgreSQL's rule and the ambiguity is reported.
