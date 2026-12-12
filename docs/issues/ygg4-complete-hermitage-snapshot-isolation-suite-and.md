---
id: ISS-ygg4
title: "Complete Hermitage Snapshot Isolation suite and add Elle-style black-box SI cycle checker over pgwire"
status: done
priority: P1
milestone: MS-0027
depends: [ISS-f3ny, ISS-rqyp, ISS-xeye]
created: 2026-12-12
closed: 2026-12-12
---

# ISS-ygg4 — Complete Hermitage Snapshot Isolation suite and add Elle-style black-box SI cycle checker over pgwire

## Goal

Today our end-to-end `pgwire` isolation checks cover only 4 of Martin Kleppmann's Hermitage
anomalies (`G1a`, `G1b`, `P4`, `G-single`), while our black-box SI history checker
(`crates/rizzdb-txn/tests/common/si_checker.rs`) runs only in-process over the embedded API on a
single `(k, v, tag)` table without SQL, `pgwire`, secondary indexes, foreign keys, `ON CONFLICT`,
or `SAVEPOINT`s.

Build comprehensive end-to-end Snapshot Isolation verification over live `pgwire`:

1. **Complete Hermitage suite (across both `row` and `column` tables):**
   - Implement and assert prevention of all anomalies forbidden by Snapshot Isolation:
     - `G0` (Dirty Write)
     - `G1a` (Aborted Read), `G1b` (Intermediate Read), `G1c` (Circular Information Flow)
     - `OTV` (Observed Transaction Vanishes)
     - `PMP` (Predicate-Many-Preceders — tested over both full scans and `ORDERED`/`BITMAP`
       secondary index predicates)
     - `P4` (Lost Update — verifying `SQLSTATE 40001`)
     - `G-single` (Read Skew), `G-SIa` (Interference), `G-SIb` (Missed Update)
   - Explicitly document and test the expected Snapshot Isolation boundary for `G2-item` (Write
     Skew) and `G2` (Anti-dependency cycles / Phantoms) so behavior is transparent until post-v1
     SSI (`ISS-0023`).
2. **Elle-style black-box Snapshot Isolation cycle checker over `pgwire`:**
   - Implement a `--seed`-reproducible multi-client concurrent history runner & Adya dependency
     graph verifier (`ww`, `wr`, `rw` edges) against live `rizzdb-server` over `pgwire` (following
     Jepsen Elle's `list-append` and `rw-register` workloads, zero JVM required).
   - Exercise `row` and `column` tables with secondary `UNIQUE` and `ORDERED` indexes, foreign-key
     references, `ON CONFLICT`, `SAVEPOINT`/`ROLLBACK TO`, explicit `ROLLBACK`s, and optional
     `SIGKILL` + restart recovery mid-workload.
   - Verify that committed histories contain **zero cycles forbidden by Snapshot Isolation** (no
     `G0`, `G1a`, `G1b`, `G1c`, `G-SIa`, `G-SIb`, `P4`, or lost committed transactions across
     restart), and print a minimal counterexample cycle on failure.
3. **Wire into `scripts/verify-pg-compat.py` and `nightly.yml`**, fixing any concurrency or
   visibility defects discovered.

## Tests

- Unit tests verifying the Adya/Elle cycle detector catches synthetic injected `G0`, `G1c`,
  `G-SIa`, `G-SIb`, and `P4` violations (mutation-testing the checker itself so it cannot silently
  pass broken histories) while accepting valid SI histories (including `G2-item`).
- Live `scripts/verify-pg-compat.py --suite isolation` passing with 0 failures on `row` and
  `column` tables (both locally and in hosted `nightly.yml`).

## Outcome

- Implemented the complete Martin Kleppmann Hermitage Snapshot Isolation suite and an Elle-style
  black-box Snapshot Isolation cycle checker over live `pgwire` in `scripts/hermitage_elle.py`
  and wired both into `scripts/verify-pg-compat.py` (`--suite isolation`, run in both local and
  hosted `nightly.yml` `pg-compat`):
  1. **Complete Hermitage suite (`run_hermitage_suite`, across `row` and `column`):** asserts
     prevention of `G0` (Dirty Write), `G1a` (Aborted Read), `G1b` (Intermediate Read), `G1c`
     (Circular Information Flow), `OTV` (Observed Transaction Vanishes), `PMP`
     (Predicate-Many-Preceders over full scans, `ORDERED`, and `BITMAP` indexes), `P4` (Lost
     Update with `SQLSTATE 40001`), `G-single` (Read Skew), `G-SIa` (Interference), and `G-SIb`
     (Missed Update), plus explicit documented Snapshot Isolation boundary verification for
     `G2-item` (Write Skew) and `G2` (Phantom Write Skew) until post-v1 SSI (`ISS-0023`).
  2. **Elle-style black-box SI cycle checker (`verify_elle_si_history` &
     `run_elle_pgwire_workload`):** executes `--seed`-reproducible multi-threaded `list-append`
     workloads over live `pgwire` on `row` and `column` tables with secondary `UNIQUE` and
     `ORDERED` indexes, `FOREIGN KEY` references, `ON CONFLICT`, `SAVEPOINT`/`ROLLBACK TO`,
     explicit `ROLLBACK`s, and a dedicated mid-workload `SIGKILL` + restart recovery wave. Checks
     `G1a`, `G1b`, list-prefix forks (`G0`/`P4`), lost committed writes across crash-restart, and
     Adya `{ww, wr, rw}` dependency cycles forbidden by Snapshot Isolation (0 `rw` edges or 1 `rw`
     edge) while allowing `G2-item`/`G2` (`>= 2` `rw` edges).
- Added mutation unit tests in `scripts/tests/verify_pg_compat_test.py` (`ElleCycleDetectorTest`)
  verifying the checker rejects synthetic `G0`, `G1a` (aborted & savepoint-reverted), `G1b`,
  `G1c`, `G-SIa`, `G-SIb`, and `P4` histories while accepting valid SI histories including
  `G2-item`.
- Verified with `scripts/check-scripts.py` (53 Python files + 20 test suites + shellcheck) and
  live `scripts/verify-pg-compat.py --suite isolation --expect-pg-major 16` (**119 passed, 0
  failed** across `row`, `column`, and `SIGKILL`+restart).

