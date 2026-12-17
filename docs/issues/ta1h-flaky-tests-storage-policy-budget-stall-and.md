---
id: ISS-ta1h
title: "Flaky tests: storage-policy budget stall and pgwire fuzz replay"
status: done
priority: P2
depends: []
created: 2026-12-17
closed: 2026-12-17
---

# ISS-ta1h — Flaky tests: storage-policy budget stall and pgwire fuzz replay

## Goal

Two CPU-speed-sensitive flaky tests:

- `rizzdb-txn` `storage_policy::multi_table_budget_stall_wakes_rotating_target_tables_and_bulk_load_caps_single_row`.
  With `RIZZDB_LSM_TINY=1` and `release-checked`, six concurrent copies fail 8 of 60 runs, both
  at `3371197` and at `dde575d`. Its `effective_write_buffer_bytes` assertion races the two
  background maintenance workers (65,536 instead of 32,768).
- `rizzdb-server` `fuzz_corpus_pgwire_protocol_replay_and_mutations` failed once under load
  (0.72 s against 0.05 s) and passed on rerun. Its output was not kept.

When this closes, neither test depends on timing (or it prints its seed and budget on failure),
and the stress reproducer above passes 60 of 60.

## Outcome

- **`storage_policy` budget stall.** The 240 full-text inserts leave more dirty index bytes than
  `write_buffer_bytes / 4`, which makes a checkpoint due. When the checkpoint task ran before the
  budget assertion, it flushed both memtables and evicted the index (`task_checkpoints: 1`,
  `memtable_bytes: 0`, `index_bytes: 3935`), so `effective_write_buffer_bytes` read the full
  64 KiB. The test now runs its two workers through a test executor that keeps the checkpoint
  task idle until that assertion holds, then releases it. Stress (`RIZZDB_LSM_TINY=1`,
  `release-checked`, six concurrent copies): 40/60 before, 60/60 and 120/120 after.
- **pgwire fuzz replay.** The harness's 50 ms wall-clock statement timeout applied to the baseline
  transcripts the test asserts on, and to the harness's own seed statements, whose `expect`
  panicked on a timeout. Under eight CPU burners and 24 concurrent copies the test failed 1 of 96
  (`expected unprivileged CHECKPOINT to emit SQLSTATE 42501`), then 3 of 192 at the seed
  `INSERT`. Now `fuzz_pgwire_bytes` takes the timeout; `fuzz_pgwire_standalone` keeps 50 ms and
  `fuzz_pgwire_standalone_with_timeout` lets the test run the baselines with 60 s. A seed
  statement that times out yields no output instead of a panic. The assertions print the
  transcript output, and the test prints its mutation seed. After: 0 of 288 under the same load.

Checks: pre-push 13/13.
