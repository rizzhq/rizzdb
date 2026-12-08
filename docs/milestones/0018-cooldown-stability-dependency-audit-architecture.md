---
id: MS-0018
title: "Cooldown: stability, dependency audit, architecture review, and codebase hygiene"
status: planned
created: 2026-12-08
---

# MS-0018 — Cooldown: stability, dependency audit, architecture review, and codebase hygiene

## Goal

Stabilize, audit, and clean up the repository after the intensive demo and performance tuning sprint
(`MS-0017`, `MS-0014`, and ~25 follow-up engine/demo issues) before starting the next feature
milestone (`MS-0015` / `MS-0016` / `MS-0009`).

By the end of this cooldown milestone:
- CI (`ci.yml`) and the full `nightly.yml` matrix (`full`, `lsm-tiny`, `differentials`,
  `storage-column`) are green with zero known recurring flakes.
- The 5 open suggestion-box entries are triaged, `MS-0017` and `MS-0014` are cleanly closed,
  obsolete remote GitHub branches are deleted, and `check-closeout.py` / workflows / scripts / docs
  are lean and up to date.
- Every direct and transitive dependency in `Cargo.lock` (130 external crates, 6 duplicate versions)
  and `web/` has been evaluated against compile time, binary size, and `target/` disk footprint
  (keep vs. replace/unify vs. extract vs. implement in-house), and approved cleanups are applied.
- A fresh independent architecture, module-boundary, invariant, dead-code, and ADR/README review is
  recorded in `docs/reviews/`, missing ADRs are backfilled, and the largest monolithic production
  and test files are split into maintainable submodules without behavioral regressions.

## Exit criteria

- **E1 (Green CI & Nightly, zero known flakes — `ISS-tcst`):** `drop_column_completes_at_small_scale`
  passes across `full`, `lsm-tiny`, and `storage-column`; `bulk_load_row_and_column_reopen_wal_replay_and_indexes`
  finishes well inside the 15 s CI fast-tier guardrail; the 3 known flaky tests from
  `docs/suggestions.md` are fixed; both `ci.yml` and a full `nightly.yml` run pass on `main`.
- **E2 (Tooling, closeout speed, records & git hygiene — `ISS-cfqn`):** `--profile differentials`
  in `scripts/check-closeout.py`, `nightly.yml`, and `AGENTS.md` builds only crates containing
  differential tests; `scripts/check-scripts.py` and `scripts/records.py check` pass cleanly; stale
  non-`main` GitHub branches approved by the user are deleted; `docs/suggestions.md` triage is
  applied and `docs/roadmap.md` / `README.md` accurately reflect the codebase.
- **E3 (Full direct & transitive dependency audit and cleanup — `ISS-4kap`, `ISS-bkrf`):** Every
  direct dependency and its transitive subtree is audited with measured baseline vs. post-cleanup
  clean build time, incremental build time, release binary sizes, `target/` disk footprint, and
  duplicate-version count, with explicit keep / replace / extract / hand-roll decisions documented
  and approved cleanups merged.
- **E4 (Independent architecture review & ADR/README sync — `ISS-jqcp`):** An independent review in
  `docs/reviews/` evaluates crate/module boundaries, dead code, duplicated fast paths, invariants,
  and ADR/README drift; missing ADRs for recent format/architecture contracts are added and
  `README.md` is updated.
- **E5 (Targeted module & test splits — `ISS-92d3`, `ISS-2jy4`):** The highest-priority oversized
  production modules (e.g., `encoding.rs`, `admin.rs`, and top review picks) and giant integration
  test files (starting with `crates/rizzdb-query/tests/sql.rs` at 8,684 LOC) are split into clean
  submodules with zero behavior change (`scripts/check-move.py` where applicable) and no fast-tier
  test hovering near the 15 s CI timeout.

## Protocol

- **Dependency & build measurements (`ISS-4kap`, `ISS-bkrf`):** Measure on the same Linux host with
  a clean `CARGO_TARGET_DIR` (`cargo build --workspace --timings`, `cargo build --workspace --release`,
  `cargo test --workspace --no-run`), recording wall-clock compile times, `du -sh` of the target
  directory, stripped/unstripped sizes of `rizzdb-server`, `rizzdb-demo-shop`, and `rizzdb-otel`,
  and `cargo metadata` external/duplicate crate counts before and after changes.
- **Independent review (`ISS-jqcp`):** Follows the review rule in `AGENTS.md` (do not read past
  archived reviews while writing the new one).
- **Structural refactors (`ISS-92d3`, `ISS-2jy4`):** Pure code moves/splits keep commits separate
  from logic edits and are verified with `scripts/check-move.py` where applicable and the full
  closeout matrix (`scripts/check-closeout.py`).
- **Destructive / process checkpoints:** Deleting GitHub branches, closing `MS-0017`/`MS-0014`,
  applying suggestion-box triage, and any non-trivial dependency replacement/hand-roll wait for
  explicit user approval.

## Scope

In: `ISS-tcst`, `ISS-cfqn`, `ISS-4kap`, `ISS-jqcp`, `ISS-bkrf`, `ISS-92d3`, `ISS-2jy4` (plus any
focused cleanup issues split from `ISS-4kap` or `ISS-jqcp` with user sign-off).
Out: New database features or performance milestones (`MS-0015` FTS/Block-Max WAND, `MS-0016` OTel
rollups/delta2, `MS-0010` scaling), and speculative rewrites of working engine algorithms.

