---
id: MS-0036
title: "Target architecture decisions and prototypes"
status: done
created: 2026-12-15
closed: 2026-12-15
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

## Outcome

Six ADRs fix the design of `MS-0037` to `MS-0041`; two prototypes under `experimental/` were
measured on the bench host.

| Issue | ADR | Decision |
| --- | --- | --- |
| `ISS-pygb` | ADR-0078 | Push pipelines of sources, stateless transforms and sinks with per-worker state |
| `ISS-7zqe` | ADR-0079 | `rizzdb-exec`: one logical algebra with DML and subqueries as nodes, seven optimizer stages, one evaluator, engine-wide plan cache |
| `ISS-cm08` | ADR-0080 | Explicit `QueryCtx`, one reservation interface, byte-capped batches, depth-checked visitor |
| `ISS-nand` | ADR-0081 | WAL chunk frames with a commit frame, write set spilled to private runs installed at publish |
| `ISS-zmk2` | ADR-0082 | In-memory row lock table, waiting with timeout and deadlock detection, first-committer-wins stays the authority |
| `ISS-jcnp` | ADR-0083 | Derived indexes as separate segments with signed deltas; no index inside data runs |

Exit criteria:

1. **MET.** All six issues are `done`, each with an accepted ADR.
2. **NOT MET as written.** Both prototypes were measured against the current code on the bench
   host with variants alternated and medians reported, and ADR-0078 and ADR-0083 cite the runs
   (`ms36-pipeline-1`, `ms36-bitmap-2`). But the protocol lists four suites, and each prototype
   was measured only on the workload it touches:
   - pipelines: 13 scan-class queries of `scripts/bench/compare/compare.py` over tables loaded
     by `rizzdb-sqlbench` (the repository holds no other `rizzdb-sqlbench` plan);
   - bitmap index: `fts-probe`'s facet query and the facet operation of the `eshop` benchmark.

   `oltp-embedded` and `eshop-analytics` do not run through either prototype. Waived by the
   user at review: measuring each prototype on the workload it touches is accepted.
3. **MET.** `docs/target-architecture.md` sections 3 to 5 and 9 state the decisions, and the
   goals of `MS-0038` to `MS-0041` name their ADRs. No exit criterion of a later milestone
   changed. `MS-0037` needed no change.

Findings that later milestones must act on:

- `MS-0038`: push and pull cost the same on one thread (0.987–1.004); the prototype's kernels
  are 2.7–3.3× slower than the engine where it aggregates inside the column scan, so those
  scan-level kernels must survive as source capabilities.
- `MS-0040`: the facet criterion (within 10%) holds in the prototype only while deltas hold
  about 1% of the rows (1.06–1.09×); the prototype has no real in-memory delta and no snapshot
  recheck.
- `MS-0010`: serially merged aggregate states do not scale for 100 000 groups; shared
  reference-counted text values do not scale across threads.

## Retrospective

- **Went well:** building both prototypes first gave the ADRs measured numbers, and the bitmap
  numbers changed the design (masked pieces were dropped for signed deltas after the first run).
- **Went badly:**
  - One push (`e1d4649`) went out with a failed `check-disallowed` step: an ADR cited a sibling
    ADR that did not exist yet. Fixed by the next commit; push CI was red for one commit.
  - ADR-0079's body was edited twice after acceptance for that one cross-reference line.
  - The bitmap prototype needed a second bench run because the first design question (masks
    versus named removals) only showed in the first run's numbers.
  - The issue order differed from `issue next`: both prototype issues were in progress at once
    while bench runs were queued.
- **Bench host:** three launches (`ms36-pipeline-1`, `ms36-bitmap-1`, `ms36-bitmap-2`) on
  `c3-standard-4-lssd`, each under 20 minutes.
- **Not run:** shellcheck (`CHECK_SCRIPTS_SKIP_SHELLCHECK=1`).
- **Suggestions:** six entries triaged at close: tooling fixes joined `ISS-0jjv`, the SQLSTATE
  test is a new issue, the missing `rizzdb-sqlbench` plans were already in `ISS-steg`, and two
  rules went into the process documents.
