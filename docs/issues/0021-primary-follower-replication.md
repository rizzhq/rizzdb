---
id: ISS-0021
title: "Primary-follower replication"
status: planned
priority: P1
milestone: MS-0025
depends: []
---

# ISS-0021 — Primary-follower replication

## Goal

- Follower seeded from online backup, applying leader WAL with bounded lag, consistent snapshot
  reads on followers, leader/follower crash loops.
- **Protocol model checking (tool choice deferred to `MS-0025`):** before coding failover and WAL
  streaming/divergence handling, evaluate and pick one protocol model checker from the identified
  options — **TLA+** (fast native `tlx`/`Manyan` locally + reference `TLC` in CI), **Stateright**
  (pure-Rust exhaustive BFS over a shared Sans-I/O protocol core), or **Quint** (+ `quint-connect`
  model-based testing) — to complement `shuttle` + `SimVfs` implementation testing.
- Later / exploratory: sharding, replicated logs, object storage, distributed transactions.
