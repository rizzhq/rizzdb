---
id: MS-0011
title: "Extensions"
status: dropped
created: 2026-12-03
closed: 2026-12-11
---

# MS-0011 — Extensions

## Goal

New index families, an extension framework and serializable isolation.

## Outcome

Dropped on 2026-12-11 before it started: a pluggable extension framework is out of scope for v1.
JSON indexing (`JsonShredded` / `JsonBitmap`) shipped in `MS-0019`, internal savepoints shipped in
`MS-0021` (with SQL `SAVEPOINT` moved to `MS-0020` / `ISS-fwmy`), and post-v1 items (`ISS-0022`
Vector ANN / geospatial indexes and `ISS-0023` serializable isolation / future extension API) remain
in the unattached post-v1 backlog.
