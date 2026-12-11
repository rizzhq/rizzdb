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
- Continuous WAL archiving and Point-in-Time Recovery (PITR) on top of online backups (`ISS-8ytk`);
- Explicit on-disk format stability, versioning contract, and backward-compatible upgrade test
  coverage across manifest, WAL, LSM runs, `.fts`, and `.jbm` files (`ISS-t5ag`).

Exit criteria and a protocol are set with the user before the milestone becomes active.
