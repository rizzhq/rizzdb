---
id: ISS-82a0
title: "for_seeds prints a reproduce command without the cfg and target dir a shuttle test needs"
status: done
priority: P3
depends: []
created: 2026-12-15
closed: 2026-12-17
---

# ISS-82a0 — for_seeds prints a reproduce command without the cfg and target dir a shuttle test needs

## Goal

`rizzdb_seed::for_seeds` prints a `cargo nextest run` reproduce hint on failure. For a test that
runs only under `--cfg shuttle` (`RUSTFLAGS="--cfg shuttle" CARGO_TARGET_DIR=target/shuttle cargo
test -p rizzdb-txn --release --lib <test>`), that hint does not reproduce anything: the test is
not compiled without the cfg. The shuttle history test works around it by printing the
executor's own command. When this closes, a caller of `for_seeds` can supply the reproduce
command (or its prefix), and the shuttle and loom tests that use `for_seeds` print one that
runs the failing seed.

## Outcome

`rizzdb_seed::for_seeds_reproducing(seeds, command, f)` takes a function from the running test's
name to the command that runs it; a failing or slow seed prints `RIZZDB_SEED=<seed> <command>`.
`for_seeds` uses it with `nextest_command` (`cargo nextest run <test>`), and `shuttle_command`
builds the `RUSTFLAGS="--cfg shuttle" CARGO_TARGET_DIR=target/shuttle cargo test -p <crate>
--release --lib <test>` line.

- The shuttle history test now runs its seeds through `for_seeds_reproducing` with
  `shuttle_command` instead of a plain loop. With a forced failure it printed a command that
  runs the failing seed.
- The shuttle executor keeps its own message: it is also compiled for other crates' tests, which
  do not have the seed crate (a dev-dependency).
- No loom test uses `for_seeds`, so none needed a custom command.
- `docs/testing.md` lists the new helper.
