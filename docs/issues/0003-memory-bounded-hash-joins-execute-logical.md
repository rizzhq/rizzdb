---
id: ISS-0003
title: "Memory-bounded hash joins & `execute_logical`"
status: done
depends: [ISS-0002]
---

# ISS-0003 — Memory-bounded hash joins & `execute_logical`

## Outcome

Memory-bounded `Inner`/`Left`/`Semi`/`Anti` hash joins, cardinality-based build-side choice,
`execute_logical`, nested-loop differential oracle.

## Specs

Phases [33](../archive/phases/phase-33-hash-join-and-logical-exec.md)
