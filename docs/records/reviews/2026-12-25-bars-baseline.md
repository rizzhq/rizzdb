---
date: 2026-12-25
reviewer: bars-baseline
commit: c23f7cb
status: triaged
scope: "all core subsystems (blind BARS D1-D8 baseline calibration)"
---

# Independent Review — BARS Baseline (2026-12-25)

## Summary

Four independent read-only blind auditors (partitioned across `sync`/`log`/`storage`,
`core`/`index-fmt`/`seg-orch`/`txn-core`, `sql`/`exec-core`/`exec-subq`/`query`, and
`wire-copy`/`server-ops`) evaluated every core subsystem strictly against the 8 BARS dimensions
and 1–10 anchors in [Production Readiness Rubric](../../project/readiness-rubric.md) (without
access to prior scorecard numbers, past reviews, or git history).

Only `sync` (`7.5`), `log` (`7.0`), and `storage` (`7.0`) currently meet the v1 production
readiness bar (`Readiness >= 7.0`) with zero open P0/P1 defects. One confirmed **P0** OOM/overflow
bomb was found in `exec-subq` (`IS-eeb7`), alongside localized P1 resource-bound, validation,
quoting, and oracle gaps in nine subsystems.

### Calibrated BARS Breakdown (D1–D8)

| Subsystem | D1 | D2 | D3 | D4 | `Readiness` (`min`) | Bottleneck | D5 | D6 | D7 | D8 | `Health` (`avg`) |
| --- | :---: | :---: | :---: | :---: | :---: | --- | :---: | :---: | :---: | :---: | :---: |
| `sync` | 8.0 | 8.0 | 7.5 | 7.5 | **7.5** | D3/D4 | 8.0 | 8.0 | 7.5 | 8.0 | **7.9** |
| `log` | 7.5 | 7.5 | 7.0 | 8.0 | **7.0** | D3 | 6.5 | 6.5 | 7.5 | 8.0 | **7.1** |
| `storage` | 7.0 | 7.0 | 7.0 | 8.0 | **7.0** | D1/D2/D3 | 6.0 | 5.5 | 8.0 | 7.5 | **6.8** |
| `core` | 7.0 | 7.0 | 7.0 | 6.5 | **6.5** | D4 | 5.5 | 6.0 | 7.5 | 7.5 | **6.6** |
| `server-ops` | 6.5 | 7.5 | 6.5 | 7.0 | **6.5** | D1/D3 | 7.0 | 6.5 | 7.5 | 8.0 | **7.3** |
| `query` | 7.0 | 6.5 | 7.0 | 7.5 | **6.5** | D2 | 6.5 | 6.0 | 7.0 | 7.5 | **6.8** |
| `txn-core` | 7.0 | 7.0 | 6.5 | 8.0 | **6.5** | D3 | 5.0 | 5.5 | 7.5 | 7.5 | **6.4** |
| `exec-core` | 7.0 | 7.0 | 6.5 | 7.5 | **6.5** | D3 | 4.0 | 5.0 | 7.5 | 7.0 | **5.9** |
| `wire-copy` | 7.0 | 7.0 | 6.5 | 6.5 | **6.5** | D3/D4 | 5.0 | 5.0 | 7.0 | 6.5 | **5.9** |
| `seg-orch` | 7.5 | 7.5 | 6.0 | 7.0 | **6.0** | D3 | 6.5 | 7.5 | 7.5 | 8.0 | **7.4** |
| `sql` | 7.0 | 6.5 | 5.5 | 7.0 | **5.5** | D3 | 4.5 | 5.5 | 7.0 | 6.5 | **5.9** |
| `index-fmt` | 5.5 | 5.5 | 5.5 | 6.5 | **5.5** | D1/D2/D3 | 4.5 | 4.0 | 7.5 | 6.5 | **5.6** |
| `exec-subq` | 7.5 | 5.0 | 4.0 | 6.0 | **4.0** | D3 (P0) | 8.0 | 7.5 | 7.0 | 7.0 | **7.4** |

## Findings

| # | Severity | Area | Finding | Filed / Ref |
| --- | :---: | --- | --- | --- |
| 1 | P0 | `exec-subq` | `eval_spilled_lag_lead` (`crates/rizzdb-exec/src/window/eval.rs:702`) calls uncapped, unmetered `VecDeque::with_capacity(off + 1)` on spilled `LAG` (OOM abort on large offset, overflow on `i64::MAX`) | [IS-eeb7](../issues/eeb7-fix-unbounded-vecdeque-with-capacity-off-1-oom.md) |
| 2 | P1 | `exec-subq` | `MonotonicDeque` (`crates/rizzdb-exec/src/window/sliding.rs:112-161`) has zero `Reservation` metering; `spill_oracle_harness` skips spilled `LAG`/`LEAD`, `MIN`/`MAX` deque, `RANGE`/`GROUPS`, and `WITH RECURSIVE ... UNION` | [IS-eeb7](../issues/eeb7-fix-unbounded-vecdeque-with-capacity-off-1-oom.md) |
| 3 | P1 | `sql` | `SqlBinder` (`crates/rizzdb-sql/src/ir.rs:3122-3172`) caps view nesting depth (16) but not total view expansions, allowing exponential view-DAG expansion without `Resources` cancel checks | [IS-2y3b](../issues/2y3b-unify-sql-quoting-and-guc-control-parsing-bound.md) |
| 4 | P1 | `index-fmt` | `decode_candidates` (`crates/rizzdb-index/src/segment/fulltext/mod.rs:1021-1035`) omits `rb.max() < 1 << 16` and ascending-`hi` checks enforced by `bitmap.rs:1447-1462` (debug panic / release silent `doc_id` corruption in `Candidates::push_chunk`); `TrackedRoaring` is unwired in prod decoders and `json_bitmap.rs:2780,2880` lacks `Resources` | [IS-hd59](../issues/hd59-unify-seg-framing-and-validated-candidates-codec.md) |
| 5 | P1 | `seg-orch` | Parallel FTS base build (`crates/rizzdb-txn/src/fts.rs:564-565`) allocates up to 96 MiB working set untracked by `MemoryManager`; `verify/cross.rs:255` creates a throwaway 256 MiB `MemoryManager` per blob | [IS-4y0p](../issues/4y0p-route-fts-build-online-verify-staged-unique.md) |
| 6 | P1 | `server-ops` | `Database::insert_rows_with_durability` (`crates/rizzdb/src/lib.rs:784-794`) collects the entire iterator into an unbounded `Vec<Row>` when `!all_live || has_bounds`; `Connection::set_guc` (`lib.rs:1118-1144`) leaks `SET LOCAL statement_timeout` past `COMMIT`/`ROLLBACK`; `VERIFY` returns `0A000` instead of `42501` (`protocol/control.rs:921-925`) | [IS-2y3b](../issues/2y3b-unify-sql-quoting-and-guc-control-parsing-bound.md) |
| 7 | P1 | `query` | `pg_catalog.rs:790-854` deparsers interpolate unquoted identifiers and hardcode `public.` (violating [ADR-0105](../adr/0105-security-invariants-trust-boundaries-pre-auth.md)); `pg_catalog.rs:51-61` `* 1000` OID stride collides past 1,000 columns/constraints; catalog scans omit `check_cancel()` | [IS-2y3b](../issues/2y3b-unify-sql-quoting-and-guc-control-parsing-bound.md) |
| 8 | P1 | `exec-core` | `PreAggJoin::should_use()` (`crates/rizzdb-exec/src/pre_agg_join.rs:217-243`) selects an unspillable path without checking memory headroom or falling back to Grace hash join + spilled aggregate | [IS-eeb7](../issues/eeb7-fix-unbounded-vecdeque-with-capacity-off-1-oom.md) |
| 9 | P1 | `wire-copy` | `handle_copy_to_stdout` (`crates/rizzdb-server/src/copy.rs:976-977`) and `write_msg` (`wire.rs:1420-1425`) allocate unmetered buffers; `pgwire_protocol` fuzz corpus has zero `COPY` frames and never exercises the X.509 DER parser (`scram.rs:425-464`) | [IS-2y3b](../issues/2y3b-unify-sql-quoting-and-guc-control-parsing-bound.md) |
| 10 | P1 | `txn-core` | Staged `CREATE UNIQUE INDEX` (`crates/rizzdb-txn/src/txn/ddl.rs:803-890`) uses a per-txn 64 MiB heuristic outside `MemoryManager` without `check_cancel()`; `txn/spill.rs` opens spill FDs directly outside `FilePool` | [IS-4y0p](../issues/4y0p-route-fts-build-online-verify-staged-unique.md) |
| 11 | P2 | `core` | No dedicated libFuzzer target for `core` parsers (`JsonTape`, `Decimal`/temporal/PG binary decoders, `ArrayVal::parse_pg_text`) and no Loom model for `MemoryManager` CAS + reclaim races | [IS-dk7q](../issues/dk7q-tighten-xtask-memory-vfs-mem-bounded-guardrails.md) |
| 12 | P2 | `log` | `VfsBlobReader` (`crates/rizzdb-log/src/blob.rs:489,654-658`) bypasses `FilePool` and slices `read_at` results without length checks (`blob.rs:333,369,503,554`); `StdVfs` `ReadPool` (`vfs.rs:752-776`) deadlocks on worker unwind | [IS-4y0p](../issues/4y0p-route-fts-build-online-verify-staged-unique.md) |

## Details

All P0/P1 findings above were verified directly against source at commit `c23f7cb`. Structural
scores (`Health`) also reflect measured monolith sprawl and copy-paste duplication (`index-fmt`
3× `.seg` framing directly produced Finding #4; `sql` `parser.rs`/`ir.rs`; `exec-core` 7 files
`> 1,500` LOC; `wire-copy` `copy.rs`; `txn-core` `ddl.rs`; `storage` 3× slab LRU & 4×
`MaintenanceRecovery` ladder).

## Reproduction

Static code-inspection review against commit `c23f7cb` paired with deterministic telemetry:

```bash
cargo xtask health
```

## Triage

Triaged on 2026-12-25 into preceding hardening & guardrails milestone
[MS-0049](../milestones/0049-architectural-guardrails-single-authority.md) (placed ahead of
`MS-0048`/`MS-0010`/`MS-0043` in [Roadmap](../../project/roadmap.md)) to eliminate the systemic
root causes by construction rather than point-patching individual bugs:

- **Findings #1, #2, #8** → [IS-eeb7](../issues/eeb7-fix-unbounded-vecdeque-with-capacity-off-1-oom.md) (`MS-0049`): fix spilled `LAG` OOM/overflow, meter `MonotonicDeque`, gate `PreAggJoin` on soft reserve/fallback, and enforce a compile-time exhaustive `WindowFunc` spill oracle.
- **Findings #1–#10 static prevention & #11** → [IS-dk7q](../issues/dk7q-tighten-xtask-memory-vfs-mem-bounded-guardrails.md) (`MS-0049`): tighten `tools/xtask` (`MemoryManager::new` ban, data-path `with_capacity` check, `direct_vfs_handles` & `// mem-bounded:` ratchets) and add `core_parsers` fuzzer + `MemoryManager` Loom model.
- **Finding #4** → [IS-hd59](../issues/hd59-unify-seg-framing-and-validated-candidates-codec.md) (`MS-0049`): unify 3× `.seg` framing & validated `Candidates` codec, delete unmetered Roaring decode, wire `Resources` in `json_bitmap`, and patch inner posting CRCs in `fts_decoder`.
- **Findings #5, #10, #12** → [IS-4y0p](../issues/4y0p-route-fts-build-online-verify-staged-unique.md) (`MS-0049`): route FTS base build, `verify/cross`, staged `CREATE UNIQUE INDEX`, `txn/spill.rs`, and `VfsBlobReader` through `MemoryManager` & `FilePool` (plus `blob.rs` slice checks and `StdVfs` `ReadPool` unwind guard).
- **Findings #3, #6, #7, #9** → [IS-2y3b](../issues/2y3b-unify-sql-quoting-and-guc-control-parsing-bound.md) (`MS-0049`): single SQL identifier quoter (`rizzdb-sql`), single GUC/control parser & `allow_maintenance` gate (`rizzdb-query`), `SqlBinder` view-DAG expansion cap + `Resources` cancel, chunked `insert_rows`, metered `COPY TO STDOUT`, and `COPY`/X.509 DER/view fuzz seeds.
- **Monolith splits (`parser.rs`, `select.rs`, `ddl.rs`, `copy.rs`)** → deferred to `Prep on touch` when future milestones touch those subsystems; `Rewrite` threshold in [Production Readiness Rubric](../../project/readiness-rubric.md) calibrated to `Readiness < 6.0` and `Health < 5.5`.
