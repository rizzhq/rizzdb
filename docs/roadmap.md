# RizzDB Roadmap

The direction: the milestone the work is on now, the next ones, and later ones. Each milestone
is a record in [milestones/](milestones/README.md) with its goal, its exit criteria and its
protocol; its issues are in [issues/](issues/README.md) (`milestone: MS-NNNN`). This page is
written by hand and changed when the user moves the work to another milestone.

```bash
scripts/records.py milestone list --all             # every milestone and its state
scripts/records.py issue list --milestone active    # the active milestone's issues
scripts/records.py issue next                       # what to work on
```

## Now

- [MS-0008 — Measured against PostgreSQL, SQLite and DuckDB](milestones/0008-measured-against-postgresql-sqlite-and-duckd.md):
  fast where the best products are: the engine comparison (also against ClickHouse) says how
  far RizzDB is from each, and the largest gaps close.

## Next

- [MS-0007 — Real clients over the wire](milestones/0007-real-clients-over-the-wire.md):
  PostgreSQL drivers work against the server, with authentication, TLS and timeouts.

## Later

- [MS-0009 — Verification gaps closed](milestones/0009-verification-gaps-closed.md): crash
  loops with concurrent writers, fuzzing, more loom models, fault injection.
- [MS-0010 — Scaling on one node and beyond](milestones/0010-scaling-on-one-node-and-beyond.md):
  multi-way joins and spilling, partitions, replication.
- [MS-0011 — Extensions](milestones/0011-extensions.md): new index families, an extension
  framework, serializable isolation.

## Done

- [MS-0001](milestones/0001-p0-storage-correctness-prototype.md) to
  [MS-0004](milestones/0004-p3-consolidation.md): P0–P3, from the storage prototype to the
  consolidated HTAP engine; [MS-0005](milestones/0005-p4-query-engine-and-server.md) (P4) was
  dropped for this plan. Their plans and decision logs are in [archive/](archive/).
- [MS-0006 — The demo on Cloud Run is fast and robust](milestones/0006-demo-fast-and-robust.md):
  closed on 2026-12-04; four of five criteria met, the cold start missed by one start of 60.
