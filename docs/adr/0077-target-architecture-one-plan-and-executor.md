---
id: ADR-0077
title: "Target architecture: one plan and executor, segment indexes, oracle gates"
status: accepted
created: 2026-12-15
issues: [ISS-7jy8]
---

# ADR-0077 — Target architecture: one plan and executor, segment indexes, oracle gates

- **Related:** ADR-0008, ADR-0009, ADR-0050, ADR-0062, ADR-0063, ADR-0064, ADR-0065, ADR-0067

## Context

Three consecutive milestones (`MS-0028`, `MS-0029`, `MS-0032`) ran blind audits that never
reached zero P0 findings: 17 rounds, 6 rounds, then 20 P0s in two rounds. The findings repeat in
three classes. The same SQL semantics is implemented on about 16 execution routes with about six
expression evaluators. An expression's static type does not bind its runtime value. Memory and
cancellation bounds are enforced per call site (about 150 each) and by token lints with marked
exemptions. Below the query layer, bitmap indexes are fully resident, the full-text index is
capped and rebuilt by a table scan after an unclean shutdown, a transaction must fit one 16 MiB
WAL record, and index deltas are computed under the global commit lock. Consolidation inside the
existing structure removed code but not the classes.

## Decision

1. **Keep** `Vfs`, WAL, manifest, run formats, compaction, MVCC snapshots, group commit, parser,
   binder and the verification stack. **Design anew** everything between the bound statement and
   rows, and the derived indexes with their place in the commit path. The target is described in
   [docs/target-architecture.md](../target-architecture.md).
2. **One query engine, our own.** One logical plan algebra for every statement (DML and
   subqueries are nodes), one optimizer in which every access path is a scan alternative, one
   physical operator tree with one vectorized expression evaluator. Types are final after
   binding; the AST is private to `rizzdb-sql`; the query context is an explicit value. It is
   built beside the current engine and replaces it at once.
3. **Derived indexes are segments:** a bounded in-memory delta plus immutable files registered
   in the manifest and completed by WAL replay. Whether a segment is its own file or part of a
   data run is decided by prototype in `MS-0036`.
4. **Commit path:** index deltas are computed in preparation; a transaction may span several WAL
   records and spill its write set; row locks provide `FOR UPDATE` and `FOR SHARE`.
5. **Product envelope:** no architectural ceiling on data relative to RAM (verified at 10×),
   transactions bounded by disk, results always streamed.
6. **Exit gates are automatic oracles** (type and value agreement, resources, index versus scan,
   larger than memory, PostgreSQL differential, performance). A blind audit runs once per
   milestone as a source of oracle cases, not as a zero-finding gate.
7. **P0 by threat model:** loss or corruption of committed data, an isolation violation, a wrong
   result without an error, a server crash or hang, or exceeding the process's hard memory cap.
   A statement that exhausts its own budget and fails with a proper error, or is cancelled within
   a bounded delay, is not P0.
8. **Order:** `MS-0036` decisions and prototypes, `MS-0037` oracles, `MS-0038` query engine,
   `MS-0039` commit path, `MS-0040` index segments, `MS-0041` memory. New SQL surface, server
   operations, replication and format stability wait until after them; the on-disk format stays
   unstable meanwhile.

## Alternatives considered

- **Continue consolidating in place:** three milestones show the audit yield does not fall while
  the old routes exist beside the new ones.
- **Rewrite the whole database:** discards the storage, recovery and concurrency core, which is
  sound and is where defects are most expensive to find.
- **Adopt DataFusion as the query engine:** brings an optimizer, spill and parallelism, but its
  type and coercion semantics differ from PostgreSQL's, it requires Arrow and an async runtime
  against ADR-0009 and ADR-0050, and index scans inside one snapshot are the product's core.

## Consequences

Feature work stops until the switch to the new engine. Two engines exist side by side during
`MS-0038`; only P0s are fixed in the old one. Most marker lints of `cargo xtask
check-disallowed` are replaced by module visibility. The WAL, manifest and index file formats
change again. Each numbered decision is refined by its own ADR in `MS-0036`.
