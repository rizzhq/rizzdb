---
id: MS-0043
title: "Native vector type and hybrid search"
status: planned
created: 2026-12-22
---

# MS-0043 — Native vector type and hybrid search

## Goal

Add native vector storage, MVCC-consistent vector indexing, and first-class hybrid search (combining
BM25 full-text, vector similarity, and faceted/structured filtering over the same MVCC snapshot)
before freezing the v1.0 on-disk format in `MS-0025` ([positioning.md](../positioning.md)):

- Native fixed-dimension `VECTOR(N)` column type in row and column-primary tables with
  `pgvector`-compatible SQL distance operators (`<->` L2, `<=>` cosine, `<#>` inner product) and
  PostgreSQL wire-protocol encoding so standard clients and ORMs work out of the box;
- Manifest-registered, MVCC-consistent vector index segments (starting with a compact quantized /
  ANN index family with bounded memory and zero crash-recovery rebuilds, following
  [ADR-0083](../adr/0083-derived-indexes-are-manifest-registered-segments.md));
- First-class hybrid retrieval in a single transactional query: combining BM25 (`fts_match` /
  `bm25()`), vector similarity, and bitmap/structured filters via Reciprocal Rank Fusion (RRF) or
  weighted score fusion with exact snapshot equivalence and zero CDC lag;
- Verification via MVCC snapshot-equivalence oracles, recall/latency benchmarks against
  PostgreSQL + `pgvector` / `pg_search`, and crash/verify coverage so the vector segment format is
  ready for the `MS-0025` format freeze and `MS-0035` real-world AI/search workloads.

Exit criteria and a protocol are set with the user before the milestone becomes active.
