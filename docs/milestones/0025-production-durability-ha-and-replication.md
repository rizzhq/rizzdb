---
id: MS-0025
title: "Production durability, HA, and replication"
status: planned
created: 2026-12-11
---

# MS-0025 — Production durability, HA, and replication

## Goal

Deliver the durability, high-availability, and format-stability guarantees required for production
cloud deployments ([positioning.md](../positioning.md)):

- Primary-follower streaming WAL replication seeded from online backup with bounded lag,
  consistent snapshot reads on followers, and crash/failover verification (`ISS-0021`);
- Continuous WAL archiving and Point-in-Time Recovery (PITR) on top of online backups (`ISS-8ytk`),
  including cross-host restore drills, measured recovery-window (RPO/RTO) verification, and
  recovery under long-running compaction pressure ([2026-12-12-astra.md](../reviews/2026-12-12-astra.md));
- Instant Copy-on-Write (CoW) local database cloning and branching over immutable `.run`/`.seg`/
  `.blb` snapshots with independent manifest and GC isolation (`ISS-2zwe`);
- Explicit on-disk format stability, versioning contract, and backward-compatible upgrade /
  cross-version transition test coverage across manifest, WAL, LSM runs, `.seg` (bitmap, JSON,
  FTS, vector), and `.blb` files, including forward-compatible hooks for post-v1 evolution
  (extensible index-family and column-encoding tags + manifest feature flags, optional storage
  tier/location metadata for future S3/GCS cold-run tiering, and a self-describing versioned
  logical WAL envelope for replication, CDC, and future IVM) (`ISS-t5ag`).

### Formal verification / model-checking note (selection deferred to milestone start)

Before implementing the primary-follower WAL replication and failover protocol (`ISS-0021`), plan
to model-check the protocol state machine alongside implementation-level `shuttle` / `SimVfs`
simulation. Candidate approaches identified so far (final choice deferred until `MS-0025` is
activated):

- **TLA+ (`.tla` / `.cfg`):** concise protocol specification with fast native local iteration
  (`tlx` in Rust or `Manyan` in C11, no JVM) and reference exhaustive checking via Java `TLC` in
  nightly CI (optionally paired with trace validation).
- **Stateright (pure Rust):** exhaustive multi-threaded BFS model checking in Rust over a clean
  Sans-I/O protocol state machine shared directly with production code (zero spec-to-code gap).
- **Quint (+ `quint-connect`):** typed TLA+-family syntax with fast simulation and model-based
  testing hooks against Rust (exhaustive verification still uses Apalache/TLC).

Exit criteria and a protocol are set with the user before the milestone becomes active.
