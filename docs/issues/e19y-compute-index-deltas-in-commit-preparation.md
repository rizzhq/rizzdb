---
id: ISS-e19y
title: "Compute index deltas in commit preparation"
status: done
priority: P1
milestone: MS-0039
depends: []
created: 2026-12-15
closed: 2026-12-17
---

# ISS-e19y — Compute index deltas in commit preparation

## Goal

Publishing a commit tokenizes text and flattens JSON for every changed document under the global commit lock. Move the computation of all index deltas to the prepare step so publish only installs them; write throughput on a table with a full-text index must not fall with document length.

## Outcome

Moved full-text tokenization and JSON path flattening out of `EngineInner::publish_one` (under the global commit lock) into `Txn::prepare` (lock-free, parallel across writers):

- `rizzdb-index`: added `PreparedFtsTerm` / `PreparedFtsDoc` with `FtsIndex::insert_prepared_doc` (single-lookup `BTreeMap::entry` install moving owned `Vec<u32>` positions without copying) and `PreparedJsonEvent` / `PreparedJsonDoc` with `JsonBitmapIndex::insert_prepared_doc`.
- `rizzdb-txn`: added `PreparedSidecarCommit` and `SidecarIndexStore::{prepare_commit, apply_prepared_commit}` with a lock-free `LiveSidecar::active` guard, wired `fts_deltas` and `jbm_deltas` through `Prepared` → `Pending` → `publish_one`, and bounded `FtsIndex::eager_refresh_bytes` by `doc_count <= 256` so high-throughput single-row commits do not scan postings under the commit lock.
- `rizzdb-bench`: added `fts-write` subcommand measuring 16-writer single-row FTS commit throughput for 100 B vs 100 KiB documents (benchmarking Criterion 3 on the dedicated bench host at milestone closeout).
- Tests: added `prepared_fts_and_json_deltas_work_across_dml_and_run_in_prepare` verifying INSERT/PATCH/DELETE correctness and off-lock preparation; all `rizzdb-index`, `rizzdb-txn`, and `--pre-push` checks pass.

