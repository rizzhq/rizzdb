---
id: ISS-n7jd
title: "Integrate adversarial black-box regression checks and eliminate CPU-speed-sensitive test flakes"
status: done
priority: P2
depends: []
created: 2026-12-13
closed: 2026-12-17
---

# ISS-n7jd — Integrate adversarial black-box regression checks and eliminate CPU-speed-sensitive test flakes

## Goal

Two verification gaps remain in the maintained test suite:

1. High-signal black-box adversarial scenarios developed during independent reviews (server FD/slot
   liveness under exhaustion, `pgwire` fuzzing, `DROP`/`TRUNCATE` crash atomicity, `UNIQUE`
   backfill concurrency, and storage bit-flip checks) currently live only as standalone scripts
   under `docs/reviews/` rather than in maintained regression suites.
2. Time-sensitive tests (wall-clock `statement_timeout`, sleep-based concurrency waits, or
   join/memory-cap races under fast `release-checked` CI runners) can flake depending on host CPU
   speed.

Promote the highest-signal adversarial black-box checks into the maintained regression suite
(fast deterministic slices where cheap, heavy runs in `nightly.yml` / `tests/slow`), and audit
timeout/sleep-based tests across the workspace to ensure they are CPU-speed-independent (using
simulated clocks or bounded-memory probes that cannot race memory limits).

## Outcome

**Black-box scenarios.** `scripts/verify-blackbox.py --server-bin PATH` runs eleven scenarios, each
against its own `rizzdb-server` process, checking outcomes that do not depend on host speed (bounded
polls, never sleep-then-assert; every failure prints its rerun command). It runs nightly as the
`blackbox` job on the shared debug server binary; locally the whole suite takes about a minute.

| Review probe | Scenario |
| --- | --- |
| server liveness: fd exhaustion | `accept-emfile` (real `RLIMIT_NOFILE`; the Rust test fakes `EMFILE`) |
| server liveness: COPY memory, failed COPY | `copy-unterminated-row`, `copy-failure-leaves-no-rows` |
| wire fuzz `heavy`, regex stack, parser blowup, `replace` | `bounded-statements` (13 statements, RSS growth < 400 MiB, each ends within 120 s) |
| `DROP`/`TRUNCATE` crash atomicity | `ddl-crash-drop`, `ddl-crash-truncate` (seeded kill points; rebuilt indexes still enforce) |
| `UNIQUE` backfill | `unique-index-backfill` (24 variants incl. restart; PostgreSQL comparison dropped) |
| archive-then-`TRUNCATE` beside an insert | `truncate-beside-insert` |
| storage bit flips | `bitflip-row`, `bitflip-column` |
| disk full | `enospc` (root or passwordless `sudo`, else SKIPPED) |

Not promoted, because maintained tests already cover them: the wire fuzz's random message
sequences (`fuzz_corpus.rs` and the `fuzz-smoke` job), the backtracking-regex timeout and cancel
(`pgwire_regex_adversarial_liveness_and_2201b`), and `COMPACT` of a healthy table (its probe waits
for background compaction with fixed sleeps).

**Found on the way:** ISS-9qex (P2) — a statement timeout while rows stream closes the connection
instead of sending `57014`.

**Timing audit.** The server, `rizzdb-txn` and facade suites ran 6 times with twice as many busy
loops as cores; three tests timed out (5 s) in every round between them:

- `sync_tests::handover::wait_for_index_waits_out_the_backoff_of_an_attach_overflow`: its
  `SimClock` ticker advanced 1 ms per `yield_now`, 10 000 yields under load. Now 100 ms steps.
- `read_bounds::wide_row_streams_hand_over_byte_bounded_batches`: 1.9 s even unloaded (fast tier
  target < 1 s); now 12 rows of 1 MiB instead of 24, still at least 3 byte-bounded batches (0.8 s).
- `pgwire_extended::materialized_result_holds_pool_during_slow_read_and_statement_timeout_aborts_wire_write`:
  on a busy host the 80 ms timeout fires before the first row, the statement ends with `57014` on
  an open connection, and the test waited forever for EOF. It now accepts either bounded outcome,
  under a 10 s read timeout.

Three sleep-then-assert waits in the pre-auth and prepared-statement pool tests became bounded
retries. After the changes: 8 of 8 loaded rounds of those suites and 3 of 3 of the rest of the
workspace (1,058 tests) passed. `docs/testing.md` states the rule (checklist item 5).
