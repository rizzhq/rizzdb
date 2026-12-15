---
id: ISS-cm08
title: "ADR: explicit query context for memory, cancellation and limits"
status: planned
priority: P1
milestone: MS-0036
depends: []
created: 2026-12-15
---

# ISS-cm08 — ADR: explicit query context for memory, cancellation and limits

## Goal

Budget and cancellation live in thread-locals and are charged at about 150 call sites each, often after the memory is already held. Write the ADR for the query context passed to operators, the single memory-reservation interface of blocking operators (with spill as a later implementation of it), byte-capped batches and the depth-checked tree visitor ([target architecture](../target-architecture.md) section 3).
