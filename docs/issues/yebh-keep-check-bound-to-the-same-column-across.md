---
id: ISS-yebh
title: "Keep CHECK bound to the same column across renames"
status: planned
priority: P0
milestone: MS-0026
depends: []
split-from: ISS-z1w5
created: 2026-12-11
---

# ISS-yebh — Keep CHECK bound to the same column across renames

## Goal

Keep a CHECK on its original column across RENAME COLUMN and subsequent reuse of the
old name. In [Astra's review](../reviews/2026-12-11-astra.md#schema-changes), a valid
write fails with 42703 after a rename, then a negative amount passes once the old name is
reused for a different column.

Maintain expression identity across schema changes or reject an unsupported change atomically.
Include quoted identifiers, strings equal to a column name and multi-column checks. Validate
introspection, INSERT, UPDATE, COPY, checkpoint and reopen for row and column tables.
