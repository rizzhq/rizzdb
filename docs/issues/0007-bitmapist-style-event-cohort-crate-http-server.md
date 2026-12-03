---
id: ISS-0007
title: "`bitmapist`-style event/cohort crate & HTTP server"
status: done
depends: []
---

# ISS-0007 — `bitmapist`-style event/cohort crate & HTTP server

## Outcome

Core primitives (`DataType::Bytes` across WAL/LSM/SQL/pgwire; full roaring set-algebra and chunk
serialization on `PBitmap`) plus isolated crate `crates/rizzdb-events` (re-exported as
`rizzdb::events`) with raw binary roaring-chunk persistence, hot/cold LRU + O(1) `open_lazy`,
`Durability::Sync`/`Async` + `flush()`, `TimeBucket`, `EventExpr`, `CohortTable`, HTTP/1.1
keep-alive JSON server (`EventHttpServer` + `rizzdb-events-server`), and `events-cohort`
benchmark (embedded: 272k/791k marks/s, 0.29 ms reopen, 751 µs 12×8 cohort; HTTP/1.1 TCP:
219k/483k marks/s, 1.27 ms 12×8 cohort — 2.7–5.7× faster batch writes and 3.3× faster cohorts
than `todoist/bitmapist-server`).

## Specs

Phases [49](../archive/phases/phase-49-event-and-cohort-analytics.md), [50](../archive/phases/phase-50-event-store-chunk-persistence.md), [51](../archive/phases/phase-51-bytes-and-event-lru.md)
