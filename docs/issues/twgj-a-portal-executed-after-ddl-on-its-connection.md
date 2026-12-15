---
id: ISS-twgj
title: "A portal executed after DDL on its connection sends rows matching its RowDescription"
status: done
priority: P0
milestone: MS-0032
depends: []
created: 2026-12-15
closed: 2026-12-15
---

# ISS-twgj — A portal executed after DDL on its connection sends rows matching its RowDescription

## Goal

Audit D3-F5. After DDL on the same connection (`ALTER TABLE ... ADD COLUMN`), executing an
already bound portal sends rows whose shape no longer matches the RowDescription sent at
Bind/Describe. When it closes, such an Execute either re-plans to the described shape or fails
with a clean `0A000`/"cached plan must not change result type" error, as PostgreSQL does.

## Outcome

A portal remembers the column types it described; Execute (streaming and buffered) fails with
`0A000` "cached plan must not change result type" when DDL changed the shape since, as
PostgreSQL does. Regression test `a_described_portal_fails_when_ddl_changed_its_shape` (fails
without the fix).
