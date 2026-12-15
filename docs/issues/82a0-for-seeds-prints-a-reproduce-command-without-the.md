---
id: ISS-82a0
title: "for_seeds prints a reproduce command without the cfg and target dir a shuttle test needs"
status: planned
priority: P3
depends: []
created: 2026-12-15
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
