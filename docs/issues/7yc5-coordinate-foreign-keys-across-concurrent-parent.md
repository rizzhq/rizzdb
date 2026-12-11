---
id: ISS-7yc5
title: "Coordinate foreign keys across concurrent parent and child commits"
status: planned
priority: P0
milestone: MS-0026
depends: []
split-from: ISS-z1w5
created: 2026-12-11
---

# ISS-7yc5 — Coordinate foreign keys across concurrent parent and child commits

## Goal

Prevent two successful SQL commits from leaving a non-null foreign key without a parent.
In [Astra's review](../reviews/2026-12-11-astra.md#concurrent-foreign-keys), session A inserts
a child while B deletes the parent. Both commit in either order. The same failure occurs on
a referenced secondary unique key update. Each layout produced 60 orphaned rows in 72 targeted
schedules. The other 12 attempted unsupported primary key changes.

Coordinate parent and child key dependencies through commit, including in-flight commits. Keep
unrelated keys concurrent. Test INSERT and COPY against DELETE and key UPDATE, all three referential
actions, both commit orders, primary and alternate keys including keyless parents, rollback to a
savepoint, and reopen. An abort or a correctly serialized result is acceptable. A committed orphan
is never acceptable.
