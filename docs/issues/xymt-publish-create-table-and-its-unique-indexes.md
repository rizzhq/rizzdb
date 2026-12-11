---
id: ISS-xymt
title: "Publish CREATE TABLE and its unique indexes atomically"
status: planned
priority: P0
milestone: MS-0026
depends: []
split-from: ISS-z1w5
created: 2026-12-11
---

# ISS-xymt — Publish CREATE TABLE and its unique indexes atomically

## Goal

Make CREATE TABLE with UNIQUE constraints atomic for readers, writers and recovery.
In [Astra's review](../reviews/2026-12-11-astra.md#schema-changes), reusing an existing
constraint index name returns 42P07 after the new table has been published. A retry with
IF NOT EXISTS succeeds and duplicate keys can be stored.

A failed statement must leave neither a visible table nor stray indexes. Test collisions
on the first and later unique indexes, concurrent observation during publication, failure
injection and reopen on both layouts. Every visible successful creation must enforce all
declared constraints from its first write.
