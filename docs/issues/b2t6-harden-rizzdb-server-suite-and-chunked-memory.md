---
id: ISS-b2t6
title: "Harden rizzdb-server::suite and chunked_memory_bound against profile.ci contention timeouts"
status: done
priority: P2
depends: []
created: 2026-12-19
closed: 2026-12-19
---

# ISS-b2t6 — Harden rizzdb-server::suite and chunked_memory_bound against profile.ci contention timeouts

## Goal

Under transient 4-vCPU contention during `scripts/check-closeout.py --pre-push`, seven
`rizzdb-server::suite` tests and `rizzdb-txn::chunked_memory_bound` hit `[profile.ci]`'s 5 s
terminate timeout (`slow-timeout = { period = "1s", terminate-after = 5 }`), then passed on retry.

Inspect `rizzdb-server::suite` and `rizzdb-txn::chunked_memory_bound` runtime under `[profile.ci]`
(including under CPU contention) and harden them — via nextest `threads-required` scheduling and/or
lighter debug fixture sizing where safe without losing coverage — so repeated `[profile.ci]` runs
complete cleanly with ample headroom under the 1 s slow warning and 5 s terminate budget.

## Outcome

Hardened `rizzdb-server::suite` and `rizzdb-txn::chunked_memory_bound` against `[profile.ci]`
contention timeouts without reducing invariant coverage:
- Extended `.config/nextest.toml`'s `[profile.ci]` `threads-required = 2` override (previously
  `rizzdb-demo-shop::suite` only) to also cover `binary_id(rizzdb-server::suite)` and
  `binary_id(rizzdb-txn::chunked_memory_bound)`, halving thread oversubscription on 2–4 vCPU hosts.
- Split `crates/rizzdb-txn/tests/chunked_memory_bound.rs`'s combined 6-lifecycle test (`1.43 s`
  alone / `1.81 s` in pre-push) into three per-workload `#[test]` functions (chunked DML+recovery,
  compaction+index build, columnar scan) serialized by a static `Mutex` for plain `cargo test`
  `stats_alloc` isolation (`0.78 s`, `0.66 s`, `0.31 s` under `[profile.ci]`, 0 slow warnings).
- Split the two ~0.95 s tests in `crates/rizzdb-server/tests/suite/` into focused units
  (`explicit_txn_mixed_ddl_never_commits_prior_dml_{row,column}` with `DatabaseConfig::embedded()`
  on reopen, and `pgwire_round5_portal_ast_and_max_ast_node_bounds` /
  `pgwire_round5_copy_external_key_spill_and_duplicate_detection`) and trimmed
  `pgwire_streams_large_result_sets_under_tight_memory_budget` from 2,500 to 1,200 × 1.5 KiB rows
  (`~1.8 MiB`, still `> 3.5×` the 512 KiB budget).
- Verified 65/65 tests pass in `6.48 s` (0 slow tests) idle and `8.08 s` (max test `1.05 s`) under
  8 concurrent busy-loop CPU spinners. No ADR needed (test scheduling and decomposition).
