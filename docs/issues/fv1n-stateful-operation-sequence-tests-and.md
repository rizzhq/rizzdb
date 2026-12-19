---
id: ISS-fv1n
title: "Stateful operation-sequence tests and configuration-permutation metamorphic storage test"
status: planned
priority: P1
milestone: MS-0033
depends: []
created: 2026-12-14
---

# ISS-fv1n — Stateful operation-sequence tests and configuration-permutation metamorphic storage test

## Goal

`proptest` is used in ~38 test files, but none generates *sequences of operations* with
shrinking (stateful / model-based testing), which is where storage bugs live: open, write,
compact, crash, recover, read. Storage-mode differentials compare `reference`/`lsm`/`column`,
but configuration knobs are only flipped globally (`RIZZDB_LSM_TINY=1`, `RIZZDB_STORAGE=column`),
unlike Pebble's metamorphic test that runs one operation sequence across many randomized
configurations and compares outputs.

When this closes: stateful sequence tests (with crash/reopen operations interleaved) cover the
`rizzdb-lsm` / `rizzdb-store` layer, the WAL/manifest recovery path, and the `Txn` API against
`rizzdb-model`, shrinking to minimal operation sequences; a metamorphic test runs each generated
sequence across randomized engine configurations (memtable/block/run sizes, compaction triggers,
blob out-of-row thresholds, metadata cache shares, spill budgets, cache sizes, row/column storage,
sync modes) and asserts identical observable results; cheap cases run in `[profile.ci]`, sweeps in
`tests/diff/`; seeds reproduce via `rizzdb-seed`. Study: Pebble's `internal/metamorphic`
(CockroachDB), `refs/rocksdb/tools/db_crashtest.py`.
