---
id: ISS-0006
title: "`sqllogictest` corpus & SQLite/model differentials"
status: done
depends: [ISS-0005]
---

# ISS-0006 — `sqllogictest` corpus & SQLite/model differentials

## Outcome

Zero-dependency `sqllogictest` (`.slt`) runner + 4 corpus files across `Reference`, `Lsm`, and
`Column`; seeded randomized SQL differential against `rizzdb-model`; 31-query cross-engine
differential against SQLite 3.

## Specs

Phases [48](../archive/phases/phase-48-sqllogictest-and-differentials.md)
