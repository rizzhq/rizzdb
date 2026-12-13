---
id: ISS-ppnd
title: "Iterative independent Red-Team audit rounds and zero-P0 verification gate"
status: in-progress
priority: P1
milestone: MS-0028
depends: [ISS-ef80, ISS-acg9, ISS-htvw, ISS-x22a, ISS-xzwx, ISS-1mns, ISS-j1x4, ISS-vaqg, ISS-3y66, ISS-fb58, ISS-6v2t, ISS-gann]
created: 2026-12-12
---

# ISS-ppnd — Iterative independent Red-Team audit rounds and zero-P0 verification gate

## Goal

After all `MS-0028` architectural hardening issues land, verify that no hidden P0 or critical P1
defects remain by running repeated fresh-agent independent Red-Team audits (clean context, without
reading prior reviews) across four domains:

1. **Durability, recovery & DDL atomicity** (crash injection, WAL rollover, backup, `SIGKILL`).
2. **Server liveness, protocol & resource bounds** (adversarial SQL, regex, `COPY`, `pgwire`,
   FD/connection/memory exhaustion, cancellation).
3. **Transactions, isolation, storage & compaction** (MVCC/FK/UNIQUE races, savepoints, L0/L1
   compaction, `bulk_load`, row/column parity).
4. **SQL frontend, binder, planner fast-paths & PostgreSQL semantics** (differential fuzzing
   against PostgreSQL, aliasing/scoping, types, arrays, JSON, FTS).

Any newly discovered P0/P1 defect is filed and fixed structurally (not patched), and the Red-Team
audit is repeated until a full pass reports **zero confirmed P0 findings**, alongside passing all
reproducers in `docs/reviews/2026-12-12-claude/` and full CI/nightly gates.
