---
id: ISS-cfqn
title: "Closeout, CI, tooling, docs, and GitHub branch hygiene"
status: planned
priority: P1
milestone: MS-0018
depends: []
created: 2026-12-08
---

# ISS-cfqn — Closeout, CI, tooling, docs, and GitHub branch hygiene

## Goal

Process, CI, script, and repository hygiene drifted during the demo sprint:

1. **Slow closeout release differentials (`docs/suggestions.md`):**
   `cargo nextest run --workspace --release --profile differentials` in `scripts/check-closeout.py`,
   `.github/workflows/nightly.yml`, and `AGENTS.md` compiles every workspace crate's test binaries in
   release mode even though `.config/nextest.toml`'s `[profile.differentials]` selects tests from
   only 4 crates (`rizzdb-txn`, `rizzdb-query`, `rizzdb-lsm`, `rizzdb-bench`), costing ~7–10 min of
   wasted rustc time per closeout on 2-vCPU VMs.
2. **Milestone & suggestion-box bookkeeping:** `MS-0017` (6/6 issues done) is still `active`,
   `MS-0014` (11/11 issues done) is still `planned`, `docs/suggestions.md` has 5 open entries
   (`triage due`), and `docs/roadmap.md` needs syncing after user sign-off on closing `MS-0017` /
   `MS-0014` and activating `MS-0018`.
3. **Stale GitHub branches:** 7 non-`main` branches exist on `origin` (`6` with 0 commits ahead of
   `main`, `1` superseded WIP branch for already-closed `ISS-0128`) and should be deleted once
   confirmed by the user.
4. **CI workflows, scripts, nextest filters, and misc repo files:** Audit `.github/workflows/*`,
   `scripts/*` (including `scripts/check-scripts.py`), `.config/nextest.toml` (check for obsolete
   test filter names), `tools/standing-driver`, `Dockerfile`s, and `docs/` for stale references,
   unused files, or friction.

When this issue closes:
- Closeout and Nightly `differentials` scope compilation strictly to the crates containing
  differential tests (verified to run the exact same test count before/after) with measured compile
  time savings recorded in `## Outcome`.
- User-approved stale remote branches are deleted, leaving only needed branches on GitHub.
- `scripts/check-scripts.py`, `scripts/records.py check`, and `cargo xtask check-disallowed` pass
  cleanly with obsolete nextest filters / stale workflow comments / dead scripts cleaned up.
- Triage decisions for the 5 open `docs/suggestions.md` entries are applied and documented.

