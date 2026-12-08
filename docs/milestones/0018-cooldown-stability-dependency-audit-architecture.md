---
id: MS-0018
title: "Cooldown: stability, dependency audit, architecture review, and codebase hygiene"
status: active
created: 2026-12-08
---

# MS-0018 — Cooldown: stability, dependency audit, architecture review, and codebase hygiene

## Goal

Stabilize, audit, prune, and speed up the repository and development workflow after the intensive
demo and performance tuning sprint (`MS-0017`, `MS-0014`, and ~25 follow-up engine/demo issues)
before starting the next feature milestone (`MS-0015` / `MS-0016` / `MS-0009`).

A core theme of this cooldown is **subtraction and simplification**: removing obsolete or
misaligned features, code paths, dependencies, test redundancy, and process ceremony that no longer
fit the architecture or pay for their maintenance cost.

By the end of this cooldown milestone:
- CI (`ci.yml`) and the full `nightly.yml` matrix (`full`, `lsm-tiny`, `differentials`,
  `storage-column`) are green with zero known recurring flakes.
- The testing strategy and pre-commit / pre-push / closeout gates are audited and redesigned for
  minimal developer wait time without weakening correctness guarantees.
- The development process (`AGENTS.md`, `docs/development-process.md`, `.claude/skills/`,
  `scripts/records.py`, ADR triggers) is reviewed retrospectively, ADR friction is fixed, and
  low-value ceremony is removed.
- Every direct and transitive dependency in `Cargo.lock` (130 external crates, 6 duplicate versions)
  and `web/` has been evaluated against compile time, binary size, and `target/` disk footprint
  (keep vs. replace/unify vs. extract vs. implement in-house), and approved cleanups are applied.
- A fresh independent architecture, module-boundary, invariant, dead-code, obsolete-feature, and
  ADR/README review is recorded in `docs/reviews/`, missing ADRs are backfilled, obsolete features
  or misaligned approaches approved by the user are removed, and the largest monolithic production
  and test files are split into maintainable submodules without behavioral regressions.

## Exit criteria

- **E1 (Green CI & Nightly, zero known flakes — `ISS-tcst`):** `drop_column_completes_at_small_scale`
  passes across `full`, `lsm-tiny`, and `storage-column`; `bulk_load_row_and_column_reopen_wal_replay_and_indexes`
  finishes well inside the 15 s CI fast-tier guardrail; the 3 known flaky tests from
  `docs/suggestions.md` are fixed; both `ci.yml` and a full `nightly.yml` run pass on `main`.
- **E2 (Tooling, closeout speed, records & git hygiene — `ISS-cfqn`):** `--profile differentials`
  in `scripts/check-closeout.py`, `nightly.yml`, and `AGENTS.md` builds only crates containing
  differential tests; `scripts/check-scripts.py` and `scripts/records.py check` pass cleanly;
  obsolete nextest filters, dead scripts, and stale workflow/doc references are pruned.
- **E3 (Fast pre-commit / pre-push testing strategy — `ISS-t47s`, `ISS-2jy4`):** Pre-commit,
  pre-push, and closeout test/check workflows are timed end-to-end, redundant checks and slow
  compile/link bottlenecks are eliminated, giant integration test files (starting with
  `crates/rizzdb-query/tests/sql.rs` at 8,684 LOC) are split, and measured pre-push wall-clock time
  is substantially reduced with no fast-tier test hovering near the 15 s CI timeout.
- **E4 (Development process retrospective & simplification — `ISS-ckp5`):** Process friction from
  the recent sprint (especially why ADRs were skipped/delayed and which rules/ceremony did not pay
  for themselves) is evaluated with the user, and `AGENTS.md`, `docs/development-process.md`,
  skills, and tooling are streamlined accordingly.
- **E5 (Full direct & transitive dependency audit and cleanup — `ISS-4kap`, `ISS-bkrf`):** Every
  direct dependency and its transitive subtree is audited with measured baseline vs. post-cleanup
  clean build time, incremental build time, release binary sizes, `target/` disk footprint, and
  duplicate-version count, with explicit keep / replace / extract / hand-roll decisions documented
  and approved cleanups merged.
- **E6 (Independent architecture, pruning & ADR/README sync — `ISS-jqcp`, `ISS-92d3`):** An
  independent review in `docs/reviews/` evaluates crate/module boundaries, obsolete or misaligned
  features/approaches to delete, dead code, duplicated fast paths, invariants, and ADR/README
  drift; missing ADRs are backfilled, `README.md` is updated, user-approved removals are executed,
  and the highest-priority oversized production modules are split cleanly (`scripts/check-move.py`
  where applicable).

## Protocol

- **Dependency & build measurements (`ISS-4kap`, `ISS-bkrf`, `ISS-t47s`):** Measure on the same
  Linux host with a clean `CARGO_TARGET_DIR` (`cargo build --workspace --timings`,
  `cargo build --workspace --release`, `cargo test --workspace --no-run`, plus timed pre-push and
  closeout runs), recording wall-clock times, `du -sh` of `target/`, stripped/unstripped binary
  sizes (`rizzdb-server`, `rizzdb-demo-shop`, `rizzdb-otel`), and `cargo metadata` external and
  duplicate crate counts before and after changes.
- **Independent review (`ISS-jqcp`):** Follows the review rule in `AGENTS.md` (do not read past
  archived reviews while writing the new one).
- **Structural refactors (`ISS-92d3`, `ISS-2jy4`):** Pure code moves/splits keep commits separate
  from logic edits or feature removals and are verified with `scripts/check-move.py` where
  applicable and the full closeout matrix (`scripts/check-closeout.py`).
- **Destructive / architectural checkpoints:** Removing user-facing features or capabilities,
  changing process gates/exit criteria, and any non-trivial dependency replacement/hand-roll wait
  for explicit user approval.

## Scope

In: `ISS-tcst`, `ISS-cfqn`, `ISS-t47s`, `ISS-ckp5`, `ISS-4kap`, `ISS-jqcp`, `ISS-bkrf`, `ISS-92d3`,
`ISS-2jy4` (plus any focused removal/cleanup issues split from `ISS-4kap` or `ISS-jqcp` with user
sign-off).
Out: New database features or performance milestones (`MS-0015` FTS/Block-Max WAND, `MS-0016` OTel
rollups/delta2, `MS-0010` scaling), and speculative rewrites of working engine algorithms.


