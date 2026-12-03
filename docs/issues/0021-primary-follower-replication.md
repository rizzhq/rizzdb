---
id: ISS-0021
title: "Primary-follower replication"
status: planned
priority: P3
milestone: MS-0010
depends: [ISS-0020]
---

# ISS-0021 — Primary-follower replication

## Goal

- Follower seeded from online backup, applying leader WAL with bounded lag, consistent snapshot
  reads on followers, leader/follower crash loops; revisit Quint/TLA+ for the protocol.
- Later / exploratory: sharding, replicated logs, object storage, distributed transactions.
