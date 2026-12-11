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
- **SSI protocol model checking (tool choice deferred to the SSI milestone):** `rw`-antidependency
  cycle detection, `SIREAD` / predicate lock retention, and GC horizon interaction are subtle
  protocol-level invariants. Before implementing SSI, pick a model checker from the options
  identified so far — **TLA+** (fast native `tlx`/`Manyan` locally + reference `TLC` in CI),
  **Stateright** (pure-Rust exhaustive BFS over a shared Sans-I/O SSI state machine), or **Quint**
  (+ `quint-connect`) — alongside `shuttle` concurrency testing on the real `EngineInner`.
