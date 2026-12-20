---
id: ISS-y4y6
title: "Closeout-audit dialect and protocol gaps: JSON dot path in UPDATE SET, COPY portal then Sync, decimal generate_series, expression join keys"
status: planned
priority: P2
milestone: MS-0034
depends: []
created: 2026-12-15
---

# ISS-y4y6 — Closeout-audit dialect and protocol gaps: JSON dot path in UPDATE SET, COPY portal then Sync, decimal generate_series, expression join keys

## Goal

Review `docs/reviews/2026-12-15-claude.md` finding 12 (P2 items): `UPDATE k SET a = j.a::int`
rejects a JSON dot path the `WHERE` accepts; a `COPY FROM STDIN` portal followed by `Sync`
closes the connection without an ErrorResponse; `generate_series(1.5, 3)` returns no rows; a
join on `x.a = y.a + 1` runs as a nested loop. When it closes, each behaves as PostgreSQL does or
has a recorded decision (MS-0034).
