---
id: ISS-c0mf
title: "True per-document term-frequency BM25 scoring and phrase search in USING FULLTEXT"
status: planned
priority: P1
milestone: MS-0022
depends: []
created: 2026-12-11
---

# ISS-c0mf — True per-document term-frequency BM25 scoring and phrase search in USING FULLTEXT

## Goal

The 2026-12-11 independent review ([2026-12-11-claude.md](../reviews/2026-12-11-claude.md))
flagged that RizzDB's `USING FULLTEXT` postings currently store presence bitmaps without
per-document term frequencies (`tf`) or token positions — so a document repeating a term 50 times
scores identically to one mentioning it once, and phrase queries are unsupported.

Upgrade the persistent `.fts` posting format to store compact per-document term frequencies (and
optional position lists for phrase search `"exact phrase"`), compute exact Okapi BM25 with true
`tf` and field length normalization under Block-Max WAND, and verify relevance quality and latency
against ParadeDB (`pg_search` / Tantivy) on realistic e-commerce catalogs.
