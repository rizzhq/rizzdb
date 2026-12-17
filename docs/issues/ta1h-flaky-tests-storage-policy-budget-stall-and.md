---
id: ISS-ta1h
title: "Flaky tests: storage-policy budget stall and pgwire fuzz replay"
status: planned
priority: P2
depends: []
created: 2026-12-17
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
