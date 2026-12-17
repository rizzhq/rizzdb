---
id: ISS-t21d
title: "Closeout checks: gate pushes, stale crate lists, script cap, release storage modes"
status: done
priority: P2
depends: []
created: 2026-12-17
closed: 2026-12-17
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

## Outcome

- **Gated push.** `docs/development-process.md`, `docs/testing.md` and `AGENTS.md` give one
  command, `scripts/check-closeout.py --pre-push && git push origin HEAD:main`, and say never to
  chain with `;`.
- **No crate list to go stale.** `STORAGE_CRATES` is gone. `--lsm-tiny` and `--storage-column`
  select tests with the nextest filterset `rdeps(rizzdb-txn)`, which nextest derives from the
  dependency graph, from source and from nightly's archive alike. Locally it selects the same
  seven crates as the old list; on an archive it selects only the reverse dependencies inside the
  archive. The metadata test that compared the list with the graph was deleted with the list, so
  no test needs to run when a `Cargo.toml` changes.
- **Line cap.** The script shrank from 346 to 326 lines; the 350 cap stays.
- **Nightly profile by default.** The storage modes build with `release-checked` unless
  `--cargo-profile` says otherwise, so a local run matches nightly. A test covers the default and
  the override.

Checks: `check-scripts` ok (shellcheck not run), pre-push 13/13. The source-mode storage runs
were not run end to end under `release-checked` locally; nightly runs the archive mode.
