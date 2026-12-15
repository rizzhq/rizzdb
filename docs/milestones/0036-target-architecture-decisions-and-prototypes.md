---
id: MS-0036
title: "Target architecture decisions and prototypes"
status: planned
created: 2026-12-15
---

# MS-0036 — Target architecture decisions and prototypes

## Goal

Turn the [target architecture](../target-architecture.md) (`ADR-0077`) into decisions an implementer can follow, and settle its
two open design questions by measurement, before any of the rewrite starts. At its end every
later restructuring milestone (`MS-0037` to `MS-0041`) can be worked without a further design
decision.

- Plan algebra and operator tree (`ISS-7zqe`), with the pipeline model chosen by prototype
  (`ISS-pygb`).
- Query context, memory-reservation interface, byte-capped batches, depth-checked visitor
  (`ISS-cm08`).
- Index segment lifecycle, with segment versus in-run index chosen by prototype (`ISS-jcnp`).
- Multi-record transactions and write-set spill (`ISS-nand`); row locks (`ISS-zmk2`).

## Exit criteria

1. All six issues `done`, each with an accepted ADR.
2. Both prototypes report measurements against the current code by the protocol, and the ADRs
   cite them.
3. `docs/target-architecture.md` and the goals of `MS-0037` to `MS-0041` agree with the ADRs.

## Protocol

Prototypes are time-boxed, live under `experimental/` or on a scratch branch, and are not merged
into production crates. Measurements: the four benchmark suites of `MS-0032` (`oltp-embedded`, `fts-probe`, `eshop-analytics`, `rizzdb-sqlbench`), same host, builds alternated, median per benchmark, a regression is more than 10% slower.

## Scope

In: ADRs, prototypes, updates of the target architecture and of the later milestones' goals.
Out: production code changes.
