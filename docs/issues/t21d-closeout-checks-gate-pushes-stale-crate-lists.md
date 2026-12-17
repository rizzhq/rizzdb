---
id: ISS-t21d
title: "Closeout checks: gate pushes, stale crate lists, script cap, release storage modes"
status: planned
priority: P2
depends: []
created: 2026-12-17
---

# ISS-t21d — Closeout checks: gate pushes, stale crate lists, script cap, release storage modes

## Goal

Four gaps in `scripts/check-closeout.py`:

- A one-liner chaining `--pre-push` with commit and push through `;` pushed a commit that failed
  clippy. The docs should give one command that gates commit and push on the checks.
- A crate dependency change made `STORAGE_CRATES` stale. Only `scripts/check-scripts.py`
  noticed, and it runs only when `scripts/` changes. The workspace-metadata consistency test
  should run whenever a `Cargo.toml` changes.
- The script sits at its 350-line cap: raise the cap or split the script.
- `--storage-column` and `--lsm-tiny` default to the debug profile, where the resource oracle
  times out at 240 s on a 4-vCPU devbox. Nightly runs them with `release-checked`.

When this closes, the local storage modes match nightly by default, and the other three gaps are
closed.
