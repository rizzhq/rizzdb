---
id: ISS-0023
title: "Extension framework & isolation"
status: planned
priority: P3
depends: []
---

# ISS-0023 — Extension framework & isolation

## Goal

- Post-v1: serializable snapshot isolation (SSI / predicate conflicts), and (if needed post-v1)
  versioned, capability-checked extension functions, types, and index implementations.
  (Internal savepoints shipped in `MS-0021`; SQL `SAVEPOINT` is tracked in `MS-0020` / `ISS-fwmy`.)
