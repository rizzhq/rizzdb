---
id: ISS-hxbe
title: "VIEW definitions, set operations (UNION/INTERSECT/EXCEPT), and WITH RECURSIVE"
status: planned
priority: P2
milestone: MS-0023
depends: []
created: 2026-12-11
---

# ISS-hxbe — VIEW definitions, set operations (UNION/INTERSECT/EXCEPT), and WITH RECURSIVE

## Goal

Support persisted SQL views (`CREATE [OR REPLACE] VIEW`, `DROP VIEW`), set operations
(`UNION [ALL]`, `INTERSECT [ALL]`, `EXCEPT [ALL]`), and recursive CTEs (`WITH RECURSIVE`) across
embedded SQL and `rizzdb-server`, closing common query-shape gaps for reporting and application
queries.
