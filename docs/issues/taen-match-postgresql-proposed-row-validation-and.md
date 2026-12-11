---
id: ISS-taen
title: "Match PostgreSQL proposed-row validation and cardinality in upserts"
status: planned
priority: P0
milestone: MS-0026
depends: []
split-from: ISS-z1w5
created: 2026-12-11
---

# ISS-taen — Match PostgreSQL proposed-row validation and cardinality in upserts

## Goal

Prevent silent writes when PostgreSQL would reject an INSERT ON CONFLICT statement.
[Astra's review](../reviews/2026-12-11-astra.md#upsert-semantics) shows an invalid proposed
quantity updating a valid row and a single upsert updating one target twice.

Validate proposed NOT NULL and CHECK constraints before choosing a conflict action, including
DO NOTHING. Reject a second update of the same target in one statement using SQLSTATE 21000.
Verify statement rollback, RETURNING, DO UPDATE WHERE, primary and secondary arbiters,
keyless tables, both storage layouts and comparison with PostgreSQL. Do not treat skipped
foreign-key checks on a row never inserted as equivalent to NOT NULL or CHECK validation.
