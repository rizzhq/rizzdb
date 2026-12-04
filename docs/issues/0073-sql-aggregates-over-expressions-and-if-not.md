---
id: ISS-0073
title: "SQL aggregates over expressions, and IF NOT EXISTS"
status: planned
priority: P3
milestone: MS-0007
depends: []
created: 2026-12-04
---

# ISS-0073 — SQL aggregates over expressions, and IF NOT EXISTS

## Goal

Two SQL gaps met when the demo e-shop was written (Phase 52): an aggregate takes a column
reference only (`SUM(col)`, `AVG(col)`; the parser calls `parse_col_ref`), so
`SUM(qty * unit_price_cents)` needs a derived column or a subquery; and there is no
`CREATE TABLE IF NOT EXISTS` / `CREATE INDEX IF NOT EXISTS`, so an application's idempotent
start has to inspect the catalog first. PostgreSQL clients and ORMs (MS-0007) emit both.

When the issue closes, an aggregate takes any scalar expression of the row, and both
`CREATE` statements accept `IF NOT EXISTS`.

From the suggestion box (2026-12-01).
