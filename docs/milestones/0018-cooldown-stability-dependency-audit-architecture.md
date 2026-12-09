---
id: MS-0018
title: "Cooldown: stability, dependency audit, architecture review, and codebase hygiene"
status: done
created: 2026-12-08
closed: 2026-12-09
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
  and the highest-priority oversized production modules are split cleanly into cohesive submodules.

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
  from logic edits or feature removals and are verified with the full closeout matrix
  (`scripts/check-closeout.py`).
- **Destructive / architectural checkpoints:** Removing user-facing features or capabilities,
  changing process gates/exit criteria, and any non-trivial dependency replacement/hand-roll wait
  for explicit user approval.

## Scope

In: `ISS-tcst`, `ISS-cfqn`, `ISS-t47s`, `ISS-ckp5`, `ISS-4kap`, `ISS-jqcp`, `ISS-bkrf`, `ISS-92d3`,
`ISS-2jy4` (plus any focused removal/cleanup issues split from `ISS-4kap` or `ISS-jqcp` with user
sign-off).
Out: New database features or performance milestones (`MS-0015` FTS/Block-Max WAND, `MS-0016` OTel
rollups/delta2, `MS-0010` scaling), and speculative rewrites of working engine algorithms.

## Outcome

All 11 issues in `MS-0018` (9 planned + 2 P0 defects discovered during `ISS-jqcp`) are closed on
`main` with all six exit criteria met:

- **E1 (Green CI & Nightly, zero known flakes — `ISS-tcst`): MET.** Fixed
  `drop_column_completes_at_small_scale` (`Column` compression ratio target),
  `bulk_load_row_and_column_reopen_wal_replay_and_indexes` (well under 15 s), all three logged
  flaky tests, and two additional engine races (`ISS-q8k5`, `ISS-5j6j`); hosted `CI`,
  `PG Drivers E2E`, `Records`, `Scripts`, `Deploy demo`, and full `Nightly` (`full`, `lsm-tiny`,
  `differentials`, `storage-column`) pass on `main`.
- **E2 (Tooling, closeout speed, records & git hygiene — `ISS-cfqn`): MET.** Scoped
  `scripts/check-closeout.py --differentials` and `nightly.yml` dynamically from
  `.config/nextest.toml` (4 crates / 6 test targets), pruned stale remote GitHub branches, trimmed
  Docker build context by ~40 MiB, and verified `scripts/check-scripts.py`, `records.py check`, and
  `xtask`.
- **E3 (Fast pre-commit / pre-push testing strategy — `ISS-t47s`, `ISS-2jy4`): MET.** Consolidated
  88 integration test binaries into 20 grouped binaries (`-77%`), cached `xtask` fixture checks
  (`17.0 s → 2.57 s`, `-85%`), split the top 3 test monoliths (`sql.rs` 8,684 LOC → 7 files,
  `index/tests.rs` 2,900 LOC → 5 files, `encoding/tests.rs` 2,710 LOC → 3 files; incremental
  `rizzdb-query::fast` compile `15.61 s → 6.80 s`, `2.3×` faster), and cut local `--pre-push` from
  `316.4 s` to `131.1 s` (`-58.6%`) with **0 slow warnings** (max fast-tier test `4.46 s` on 2 vCPU;
  hosted `CI` fast job ~`2m17s`).
- **E4 (Development process retrospective & simplification — `ISS-ckp5`): MET.** Fixed ADR friction
  (`adr new` defaults to `accepted`, added `adr amend`, fixed `working_paths`, added milestone-close
  `## Retrospective` and drift notes), deduplicated `AGENTS.md` / skills onto
  `docs/development-process.md`, deleted `-6,518 LOC` of obsolete P3 move/MIR scripts (`check-scripts`
  `170 s → 43 s`), silenced `clippy.toml` warnings, and dropped the obsolete `removed` lint rule.
- **E5 (Full direct & transitive dependency audit & cleanup — `ISS-4kap`, `ISS-bkrf`): MET.**
  Recorded full audit in [docs/reviews/dependency-audit-2026-12.md](../reviews/dependency-audit-2026-12.md)
  and contract in [ADR-0050](../adr/0050-minimal-runtime-dependency-surface-and-optional.md).
  Locked external crates `130 → 102` (`-21.5%`), duplicate crate versions `6 → 3` (`-50%`),
  Linux proc-macros `4 → 0`, clean debug build `206.9 s → 173.5 s` (`-16.1%`), standalone
  `rizzdb-otel` down to 17 pure-Rust external crates (0 TLS/C/proc-macro/rand/HTTP).
- **E6 (Independent architecture, pruning & ADR/README sync — `ISS-jqcp`, `ISS-q8k5`, `ISS-5j6j`,
  `ISS-92d3`): MET.** Independent review in
  [docs/reviews/architecture-review-2026-12.md](../reviews/architecture-review-2026-12.md) surfaced
  and fixed two P0 defects (`ISS-q8k5` backup vs. direct `bulk_load` race; `ISS-5j6j`
  `SparseGroups::fold` memory budget enforcement), backfilled [ADR-0051](../adr/0051-direct-run-bulk-load-and-executor-based-parallel.md)
  and amended `ADR-0002`, `ADR-0034`, `ADR-0040`, `ADR-0050`, synced `README.md`, executed
  `PRUNE-1`–`PRUNE-6` (`-2,320` net diff LOC), and split all 5 Tier-1 production monoliths
  (`encoding/`, `admin/`, `fts/`, `plan/`, `facets/`) plus extracted `bulk_load.rs`.

## Retrospective

- **What worked well:** Dedicating a full cooldown milestone paid off far beyond cleanup — the
  independent review (`ISS-jqcp`) caught two real P0 safety/resource-bound bugs (`ISS-q8k5`,
  `ISS-5j6j`), dependency + test consolidation cut local pre-push time by 59% and external crates
  by 22%, and ~8.8k LOC of obsolete scripts/test-only authorities/legacy experiments were deleted.
- **Friction & lessons learned:** (1) Fast-moving sprints skipped ADRs when the default status was
  `proposed` and amendments were manual — fixed in `records.py` (`accepted` default + `adr amend`).
  (2) Workspace feature unification in `cargo clippy --workspace` masked a missing explicit
  `features = ["events"]` on `rizzdb-demo-shop` (`Deploy demo` caught it); logged in
  `docs/suggestions.md` to add `rizzdb-demo-shop` and `rizzdb-otel` to standalone `PER_CRATE`
  checks in `scripts/check-closeout.py`.
- **DX / CI / monolith / ADR check:** CI ~2.2 min, local `--pre-push` ~2.2 min (0 slow tests),
  ADRs & `README.md` fully synced (`ADR-0001`–`ADR-0051`), all Tier-1 production monoliths and
  top-3 test monoliths split (every test file `< 2.5k` LOC; remaining Tier-2 files like
  `wal.rs` / `expr_eval.rs` are cohesive and non-blocking).
- **Recommendation:** Proceed directly to a feature milestone (`MS-0015` FTS/Block-Max WAND,
  `MS-0016` OTel rollups/delta2, or `MS-0009` verification gaps) once the user chooses.



