---
id: ISS-t53m
title: "Preserve FTS Top-K BM25 pushdown with deterministic tie-breaker ORDER BY bm25() DESC, id ASC"
status: planned
priority: P2
milestone: MS-0022
depends: []
created: 2026-12-11
---

# ISS-t53m — Preserve FTS Top-K BM25 pushdown with deterministic tie-breaker ORDER BY bm25() DESC, id ASC

## Goal

In the PostgreSQL + extensions evaluation (`ISS-pntd`, [pg-extensions-eval.md](../experiments/pg-extensions-eval.md)),
broad single-term BM25 search with a standard deterministic tie-breaker
(`SELECT id, name, bm25() AS score FROM products WHERE fts_match('pro') ORDER BY bm25() DESC, id ASC LIMIT 20`)
took `9.47 ms` p50 vs. ParadeDB's `1.21 ms` because `crates/rizzdb-query/src/sql/fts_pushdown.rs`
requires `select.order_by.len() == 1` to activate Block-Max WAND Top-K pushdown, falling back to
materializing and sorting all matching rows whenever a secondary tie-breaker column (`id ASC`) is
present.

Extend Top-K BM25 pushdown to accept trailing tie-breaker keys (starting with primary key `id ASC`,
matching Block-Max WAND's deterministic tie-breaking or fetching a bounded tie group) with parity
tests against full-scan sorting.
