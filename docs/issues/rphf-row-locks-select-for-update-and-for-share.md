---
id: ISS-rphf
title: "Row locks: SELECT FOR UPDATE and FOR SHARE"
status: planned
priority: P1
milestone: MS-0039
depends: []
created: 2026-12-15
---

# ISS-rphf — Row locks: SELECT FOR UPDATE and FOR SHARE

## Goal

Implement the row-lock ADR in the transaction layer and the SQL surface, verified against PostgreSQL with the Hermitage, Elle and `pg_isolation` suites.
