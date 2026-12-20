---
id: ISS-yryk
title: "Infer parameter types in COALESCE, GREATEST, NULLIF, UNION, and timestamp/interval, and type ::regclass independent of the value"
status: planned
priority: P1
milestone: MS-0034
depends: []
created: 2026-12-14
---

# ISS-yryk — Infer parameter types in COALESCE, GREATEST, NULLIF, UNION, and timestamp/interval, and type ::regclass independent of the value

## Goal

Found by the MS-0032 closeout audit ([review](../reviews/2026-12-14-claude.md)) (pgwire domain).

- Unknown parameters get no type from a sibling in `coalesce(a, $1)`, `greatest(id, $1)`,
  `nullif(id, $1)` or across `UNION` branches, so Parse/Describe fails where PostgreSQL infers it.
  Timestamp/interval arithmetic with a parameter has the same gap.
- `x::regclass` is described with one type but returns another depending on the value
  (`ir.rs` vs `funcs.rs`).

Done when these statements describe and execute with the PostgreSQL types (checked against the
reference DB) and each has a test.
