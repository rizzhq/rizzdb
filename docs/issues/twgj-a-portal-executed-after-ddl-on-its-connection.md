---
id: ISS-twgj
title: "A portal executed after DDL on its connection sends rows matching its RowDescription"
status: in-progress
priority: P0
milestone: MS-0032
depends: []
created: 2026-12-15
---

# ISS-twgj — A portal executed after DDL on its connection sends rows matching its RowDescription

## Goal

Audit D3-F5. After DDL on the same connection (`ALTER TABLE ... ADD COLUMN`), executing an
already bound portal sends rows whose shape no longer matches the RowDescription sent at
Bind/Describe. When it closes, such an Execute either re-plans to the described shape or fails
with a clean `0A000`/"cached plan must not change result type" error, as PostgreSQL does.
