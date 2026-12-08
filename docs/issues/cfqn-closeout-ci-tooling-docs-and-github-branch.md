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

1. **Slow closeout release differentials:**
   `cargo nextest run --workspace --release --profile differentials` in `scripts/check-closeout.py`,
   `.github/workflows/nightly.yml`, and `AGENTS.md` compiles every workspace crate's test binaries in
   release mode even though `.config/nextest.toml`'s `[profile.differentials]` selects tests from
   only 4 crates (`rizzdb-txn`, `rizzdb-query`, `rizzdb-lsm`, `rizzdb-bench`), costing ~7–10 min of
   wasted rustc time per closeout on 2-vCPU VMs.
2. **CI workflows, scripts, nextest filters, and misc repo files:** Audit `.github/workflows/*`,
   `scripts/*` (including `scripts/check-scripts.py`), `.config/nextest.toml` (prune obsolete
   test filter names that no longer match any test), `tools/standing-driver`, `Dockerfile`s, and
   `docs/` for stale references, dead scripts, unused files, or friction.
   *(Note: the 7 obsolete remote GitHub branches, `MS-0014`/`MS-0017` closure, and the 5-entry
   `docs/suggestions.md` triage were completed when activating `MS-0018`.)*

When this issue closes:
- Closeout and Nightly `differentials` scope compilation strictly to the crates containing
  differential tests (verified to run the exact same test count before/after) with measured compile
  time savings recorded in `## Outcome`.
- Obsolete `.config/nextest.toml` filters, stale workflow comments/steps, and dead scripts or repo
  files are pruned.
- `scripts/check-scripts.py`, `scripts/records.py check`, and `cargo xtask check-disallowed` pass
  cleanly.

