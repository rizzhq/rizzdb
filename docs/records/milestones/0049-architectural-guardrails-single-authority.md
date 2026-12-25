---
id: MS-0049
title: "Architectural guardrails, single-authority invariants, and readiness recovery"
status: planned
created: 2026-12-25
---

# MS-0049 — Architectural guardrails, single-authority invariants, and readiness recovery

## Goal

Close every systemic root cause surfaced by the independent blind BARS baseline review
([`2026-12-25-bars-baseline.md`](../reviews/2026-12-25-bars-baseline.md)) so these defect classes
cannot recur, and restore every core subsystem in
[Production Readiness Rubric](../../project/readiness-rubric.md) to `Readiness >= 7.0` before
activating feature milestones (`MS-0048`, `MS-0010`, `MS-0043`):

1. **By-construction tooling guardrails (`tools/xtask`):** close the gaps in `ADR-0113` static
   checks (`MemoryManager::new` outside init, non-constant `with_capacity` in data-path crates,
   `direct_vfs_handles` and `// mem-bounded:` baseline ratchets) and add direct `core` parser
   fuzzing + `MemoryManager` Loom coverage (`IS-dk7q`).
2. **Exhaustive spill & window bounds:** fix the P0 spilled `LAG` OOM/overflow, meter
   `MonotonicDeque`, enforce a compile-time exhaustive `WindowFunc` spill oracle, and gate
   `PreAggJoin` on soft reservation with spillable fallback (`IS-eeb7`).
3. **Single-authority `.seg` framing & metered Roaring decode:** delete the 3× copy-pasted `.seg`
   reader/writer/footer/`Candidates` codepaths in `rizzdb-index` (eliminating the FTS `rb.max()`
   divergence and preparing `index-fmt` ahead of `MS-0043`), delete the unmetered Roaring decode
   twin, wire `Resources` into `json_bitmap`, and patch inner posting CRCs in `fts_decoder`
   (`IS-hd59`).
4. **End-to-end `MemoryManager` & `FilePool` plumbing:** route parallel FTS base builds, online
   `verify`, staged `CREATE UNIQUE INDEX`, `txn/spill.rs`, and `VfsBlobReader` through engine
   budgets and pooled FDs (`IS-4y0p`).
5. **Single-authority SQL quoting, GUC/control parsing, & bounded binder/wire surfaces:** centralize
   SQL quoting (`rizzdb-sql`) and GUC/control/maintenance gates (`rizzdb-query`), cap `SqlBinder`
   view-DAG expansions with `Resources` cancellation, chunk `insert_rows_with_durability`, meter
   `COPY TO STDOUT`, and add `COPY`/X.509 DER/view fuzz seeds (`IS-2y3b`).

## Scope

In scope: the five systemic prevention & hardening issues above (`IS-eeb7`, `IS-dk7q`, `IS-hd59`,
`IS-4y0p`, `IS-2y3b`) plus a fresh independent blind re-audit at milestone close to re-calibrate
`Readiness` on touched subsystems.

Out of scope: unrelated monolith splits (`parser.rs`, `select.rs`, `ddl.rs`, `copy.rs`) — those
remain tracked as `Prep on touch` for future feature milestones that touch those subsystems.
Full `## Exit criteria`, `## Protocol`, and `## References` are finalized at activation.
