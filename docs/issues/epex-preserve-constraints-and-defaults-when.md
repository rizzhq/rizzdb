---
id: ISS-epex
title: "Preserve constraints and defaults when truncating a table"
status: planned
priority: P0
milestone: MS-0026
depends: []
split-from: ISS-z1w5
created: 2026-12-11
---

# ISS-epex — Preserve constraints and defaults when truncating a table

## Goal

Keep the schema contract of a table when TRUNCATE replaces its physical incarnation.
In [Astra's review](../reviews/2026-12-11-astra.md#schema-changes), a table that rejected
a missing parent and a negative quantity accepted both after TRUNCATE and lost DEFAULT 7.

Preserve default expressions, checks and outgoing foreign keys. Remap compacted column slots
and self-references to the new identifiers. Verify row and column tables with and without a
primary key, including a prior column drop, WAL replay, checkpoint and reopen. The same valid
and invalid statements must give the same values and error codes before and after TRUNCATE.
