---
id: MS-0021
title: "Review P0 fixes, core correctness and server hardening"
status: done
created: 2026-12-11
closed: 2026-12-11
---

# MS-0021 — Review P0 fixes, core correctness and server hardening

## Goal

Close every reproduced P0 data-safety, liveness, panic, and security defect identified in the
2026-12-11 independent evaluation ([2026-12-11-claude.md](../reviews/2026-12-11-claude.md)) and
harden `rizzdb-server` before expanding SQL breadth or deploying a production hosted cluster:

- Fix lost acknowledged commit after failed `bulk_load` manifest sync + add `SimVfs`
  "sync failed, data survived" fault (`ISS-t4bf`);
- Fix `DROP INDEX` vs. background compaction task panic, missing-WAL silent open, and backup CRC
  verification (`ISS-rsef`);
- Fix row-storage two-column `GROUP BY` panic and column-storage nullable `LIKE` 512-row rank
  panic (`ISS-0zdm`);
- Harden demo admin API auth/bounds and `rizzdb-server` security (SCRAM-SHA-256, random
  authenticated cancel key, default connection/memory/timeout limits) (`ISS-d3zt`);
- Exact `DECIMAL` literal parsing, statement-level transaction atomicity, and reliable
  `statement_timeout` sampling (`ISS-njcv`);
- Move compaction/CRC mutation killers to the push gate, widen SQL differentials past 512/4,096
  rows with flushes/updates, and fix doc/claim drift (`ISS-57jg`).

## Exit criteria

1. All 6 milestone issues (`ISS-0zdm`, `ISS-t4bf`, `ISS-rsef`, `ISS-d3zt`, `ISS-njcv`, `ISS-57jg`)
   are `done` with regression tests covering every reproduced P0/P1 finding from
   [2026-12-11-claude.md](../reviews/2026-12-11-claude.md).
2. Push CI (`CI`, `PG Drivers E2E`, `Deploy demo`, `Records`) passes on every commit, and a full
   `nightly.yml` run (`full`, `lsm-tiny`, `storage-column`, `differentials`, `fuzz-smoke`,
   `pg-drivers`, `macos-smoke`) passes on the milestone's final code commit.
3. Open entries in [docs/suggestions.md](../suggestions.md) are triaged at milestone close.

## Protocol

- Verify each issue with `scripts/check-closeout.py --fast`, targeted regression/differential tests,
  and `scripts/watch-ci.py` after push.
- Trigger `gh workflow run nightly.yml` on the final code commit and require all 7 matrix jobs green.

## Outcome

All 6 milestone issues are `done` on `main`, with green push CI on every commit and a full green
`nightly.yml` matrix on the final code commit (`88f4e26`, run `48792304922`: `full`, `lsm-tiny`,
`storage-column`, `differentials`, `fuzz-smoke`, `pg-drivers`, `macos-smoke` — 7/7 passed):

1. `ISS-0zdm` (`9d817cf`) — Fixed row-storage `groups_by_hash` `Dict::extra` cache bug and
   column-storage `ValueChunk::data_index` 512-row `RANK_SLOTS` panic.
2. `ISS-t4bf` (`1569e44`) — Added `SimVfs::fail_syncs_survived*`, poisoned the engine on failed
   direct `bulk_load` manifest sync, added `BulkLoadMode`/`BulkLoadPath`/`BulkLoadReport` +
   `bulk_load_with_mode`, and amended `ADR-0051`.
3. `ISS-rsef` (`4cca7f3`) — Fixed `DROP INDEX` vs. background compaction panics/leaks/corrupt
   poisoning, atomic WAL tail creation & missing-WAL detection, `StopBefore` `.done` ordering,
   and backup sealed-WAL CRC & coverage verification.
4. `ISS-d3zt` (`977d9ac`) — Added pure-Rust `SCRAM-SHA-256` default auth (`ADR-0055`), CSPRNG
   authenticated cancel keys, safe non-zero connection/timeout/memory defaults in `rizzdb-server`,
   and fail-closed `RIZZDB_ADMIN_TOKEN`, field bounds, safe `page_path` validation, and `/api/sql`
   caps in `rizzdb-demo-shop`.
5. `ISS-njcv` (`3771862`) — Implemented exact base-10 `DECIMAL` literal parsing (via
   `DataType::parse_decimal_literal`, respecting `ADR-0026`), statement-level rollback via
   `TxnSavepoint` in explicit transactions, SQL validation (non-finite floats, duplicate columns,
   multiple PKs, non-boolean `WHERE`/`HAVING`/`CASE WHEN`), and tighter `statement_timeout`
   sampling (including streaming equi-join build/probe cancellation).
6. `ISS-57jg` (`88f4e26`) — Promoted fast (~12 ms) LSM compaction tombstone GC and run-file
   block/meta CRC bit-flip mutation killers into `[profile.ci]`, added a 4,500-row wide-table SQL
   differential crossing 512-row `RANK_SLOTS` and 4,096-row column-chunk boundaries with
   interleaved `CHECKPOINT` and `UPDATE`s, fixed `slow_codes_decoded_by_blocks_equal_the_values`
   under `PROPTEST_CASES=256`, and aligned `docs/experiments/comparison-table.md` and `README.md`.

## Retrospective

- **What worked:** Reproducing each review finding with a minimal failing test first caught subtle
  second-order issues immediately (e.g., streaming hash-join `BuildTable` lacking cancellation checks
  in `ISS-njcv`, and `DictFsst` causing 1,024 global proptest rejects in `ISS-57jg`). Sequential
  issue-by-issue pushes with background `watch-ci.py` kept `main` continuously green across all 6
  commits, including real `psycopg`/`tokio-postgres`/`sqlx` E2E tests.
- **Friction & lessons learned:** Two small tooling nits surfaced (both logged in
  [docs/suggestions.md](../suggestions.md)): `records.py` subcommands accept `--help` as a
  positional title (`ISS-pntd`), and `xtask check-disallowed` matches the word `unsafe` inside
  string literals (`ISS-d3zt`). On 2-vCPU devboxes, debug-mode PBKDF2 in SCRAM tests briefly
  crossed the 1 s `[profile.ci]` warning threshold until rewritten as zero-alloc streaming SHA-256.
- **DX / CI / ADRs check:** `ADR-0051` amended (`ISS-t4bf`) and `ADR-0055` added (`ISS-d3zt`);
  `README.md` updated to match actual capabilities and verification; `[profile.ci]` stays ~60 s
  with 1,390 passing tests.
- **Recommendation:** Close `MS-0021` after triaging the 2 open suggestion-box entries, then
  proceed to the next feature milestone (`MS-0020` PG SQL/ORM compatibility or `MS-0022` production
  demo deployment) in a fresh session.
