---
id: ISS-vjd7
title: "rizzdb-experiment accepts and ignores flags a subcommand does not read"
status: done
priority: P3
depends: []
created: 2026-12-15
closed: 2026-12-17
---

# ISS-vjd7 — rizzdb-experiment accepts and ignores flags a subcommand does not read

## Goal

`rizzdb-experiment` reads flags lazily per subcommand and ignores any it does not read. The
MS-0029 and MS-0032 performance protocols passed `eshop-analytics --storage column --reps 7`,
and `eshop-analytics` reads neither (it always uses column storage and its own warm-run
count), so a protocol could state settings that never applied. When this closes, an unknown
flag for a subcommand is an error that names the flags the subcommand takes.

## Outcome

`rizzdb-experiment` now knows which flags each subcommand takes:

- A table lists the flags of all 15 subcommands, plus the common `--seed` and `--lsm`. Before a
  run starts, an unknown flag exits 2 with `unknown flag --x; <subcommand> takes ...`, and an
  unknown or missing subcommand prints the subcommand list and exits 2. The old usage string,
  which named subcommands that no longer exist, is gone.
- Every flag lookup goes through one reader that records the flag; after the run the binary
  panics if it read a flag missing from the table, so the table cannot drift silently.
- A unit test scans the binary's source for `"--flag"` literals and fails if one is not listed,
  or if a listed flag is never read.
- All 229 `rizzdb-experiment` invocations recorded in the bench-host suite fixtures, plus those
  in `check-bench-plain.py`, `bench-smoke.py` and `oltp-compare-sqlite.py`, use only listed
  flags.
