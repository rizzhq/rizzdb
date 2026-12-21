# QA — verification strength, CI, tooling, process and documentation truthfulness

Reviewer area tag `QA`. Commit reviewed: `77ade1a` (shallow clone, 50 commits). GitHub Actions data
via `gh api repos/rizzhq/rizzdb/actions/...` (REST), last 1,000 runs = 2026-12-13 .. 2026-12-21.
Black-box probes against `target/release/rizzdb-server` (ports 55601–55603, both servers stopped).
Nothing tracked was modified; evidence files are `docs/reviews/2026-12-21-claude/QA_*`.

Severity here: P1 = a claim/assurance gap that materially changes how much the correctness claims
can be trusted (or a serious defect); P2 = limited/local. No P0 (I did not hunt engine bugs; that
is the other reviewers' job).

**One-paragraph verdict.** The verification *machinery* is real and in places excellent (SimVfs
fault model, crash-at-every-VFS-operation loops, loom models of production primitives with
must-fail twins, self-testing xtask lints, clean CI hygiene with no retries/`continue-on-error`,
honest NOT MET verdicts in milestone records). What is oversold is the *amount* and
*independence* of the evidence: the nightly "deep matrix" is ~20 minutes of wall time whose
headline numbers hide very low fault density and fixed seeds; every PostgreSQL-compatibility
number (pg_regress, SQLancer, Elle, ORM suites, PCI 87.1%, NDCG 1.0) is produced from inputs
the project wrote or selected itself; the SQL frontend/executor (≈54k LOC, the fastest-moving
code) has a fraction of the test depth of the storage core; and the project's own records show
that no independent audit has ever come back without P0s — after three milestones failed that
exit criterion it was removed from the process. Outward-facing docs (README, positioning,
compatibility matrix) carry none of that.

---

## Findings (most trust-undermining first)

### QA-1 (P1, CONFIRMED from records) — No blind audit has ever returned zero P0s; the criterion was waived three times, then deleted; later feature work shipped un-audited
- `docs/milestones/0028-...zero.md:139-147`: 17 fresh-agent red-team rounds, 36 issues; Round 17
  still found 2 P0 + 3 P0/6 P1; exit criterion 3 "NOT MET (waived by explicit user decision)".
- `docs/milestones/0029-...sidecar.md:142`: "Zero-P0 fresh blind 4-domain Red-Team audit — NOT MET
  (user-waived)"; `0032-...:13-14` speaks of "~60 P0s found across the six MS-0029 blind rounds".
- `docs/milestones/0032-...:156-162`: both closeout audits found P0s (8, then 12); "no audit has
  shown zero P0s"; waived 2026-12-15.
- `docs/development-process.md:162-175` now states "a milestone does not use 'an audit round with
  zero findings' as an exit criterion, and rounds are not repeated until one comes back empty".
- Issue metadata: 90 of 507 issues are P0; P0s filed per day 12-13: 13, 12-14: 13, 12-15: 20,
  12-17: 5; none since — and no audit has run since. After the last audit, MS-0023 landed
  RIGHT/FULL joins, correlated subqueries, views, INTERSECT/EXCEPT, WITH RECURSIVE, window
  functions, arrays/SRFs, sequences, UUID/TIMESTAMPTZ, COPY TO, schemas in **five commits between
  17:02 and 20:59 on 2026-12-20** (`git log`: 5d2bfe1, eb2b0de, 4166e8f, 26457f8, ed966b1), closed
  next morning 6/6 MET.
- Why it matters: all those P0s were found by *reading code* while every test tier was green. The
  suites are therefore demonstrably not the gate the README "Correctness" section implies. The
  records are honest about this; README.md:8-13 ("continuously verified") and
  docs/positioning.md are silent.
- Credit: P0 fixes do carry locatable regression tests (sampled: `stateful_sequence.rs:474`,
  `rizzdb-log/tests/suite/stateful_recovery.rs:230`, `wal.rs:3951/4129`, ISS-0b2s →
  `rizzdb-lsm/src/encoding/tests/codecs_and_json.rs`).

### QA-2 (P1, CONFIRMED) — Headline nightly numbers hide low fault density, tiny workloads and fixed seeds
Latest green nightly (run 50771456998, job logs fetched):
- **sim "≥ 1M ops"**: `sim: seeds=10 total_ops=1000000 commits=54337 crashes=18 backups=19
  fault_errors=3092 bit_rot_probes=17 elapsed=20.51s`. Cause: `crates/rizzdb-bench/src/sim.rs:567`
  `heavy_divisor = (ops_len/200).clamp(1,250)` and `:583` heavy slot every `40*heavy_divisor` steps →
  at 100k ops/seed exactly 10 heavy slots per seed, 1/5 of them crashes (≈2 crashes/seed), fault
  windows 6–18 ops (`:623-624`) ≈ 0.02 % of operations. Crashes happen only at op boundaries of a
  single-threaded driver under `Maintenance::Manual`. The weekly "10M ops" therefore buys ≈200
  crash-restarts. (Mid-operation crash coverage does exist elsewhere: the `crash_at_every_operation`
  loops, e.g. `crates/rizzdb-txn/tests/fast/lsm_storage.rs:132-156` — those are the strong part.)
- **real-FS "1,000 SIGKILL cycles"** (`nightly.yml:376-383`): `cycles=800 ack_commits=2402
  elapsed=25.07s`, `cycles=200 ack_commits=576 elapsed=8.87s`, LazyFS `cycles=100 ack_commits=300
  elapsed=6.30s` → **3 acknowledged commits per cycle**, ~31 ms per cycle, fixed `--seed 1/2/3`.
  It did find a real bug once (orphan-verifier race, MS-0033 retrospective), but it is a tiny-database
  smoke, not a durability campaign.
- **pg-compat**: `verify-pg-compat: TOTAL passed=4370 failed=0 in 18.0s`; `tlp-4way passed=330
  (3.2s)`, `sqlsmith passed=80 (0.2s)`, `isolation passed=129 (9.3s)`. The job passes no `--seed`
  (`nightly.yml:288-292`); default is fixed `20261211` (`scripts/verify-pg-compat.py:1712-1715`),
  `--tlp-queries 60`, `--sqlsmith-queries 80` (`:1718-1726`). The "SQLancer TLP/NoREC/DQE/SQLsmith"
  and "Elle" stages are Python re-implementations (`scripts/sqlancer_oracles.py`,
  `scripts/hermitage_elle.py`) that replay **the same ~410 generated queries every night**. Elle
  workload: 4 threads × 20 txns over 5 keys per storage (`hermitage_elle.py:737-741`).
- **differentials** (release oracle tier): 316 tests in 52 s. **full**: 2,121 tests in 314 s.
  **fuzz-smoke**: 5 s/target with a home-grown, non-coverage-guided mutator.
- Whole nightly: median 20.4 min wall (27 green runs). Sim and crash-campaign do rotate seeds by
  run number (good); SQL-level randomized suites do not.

### QA-3 (P1, CONFIRMED) — PostgreSQL-compatibility evidence is self-curated; "PCI 87.1%" is a hand-typed rubric
- `scripts/pg_pci_scorecard.py:26` `SCORE_MAP`, `:57+` `PCI_RUBRIC`: 62 items whose
  `full/partial/unsupported` status is a string literal in the script; score = (50 + 0.5·8)/62.
  Nothing is measured. Items are worded as the list of what works (e.g. "String functions
  (TRIM/…/STRPOS)" = full); unsupported things are folded into one "partial" row per category.
- `tests/pg_regress/*.sql` are not PostgreSQL's regression files: 43 hand-written files, 4,361
  lines total, headed "Adapted from PostgreSQL pg_regress" (e.g. `join.sql` = 80 statements;
  upstream is thousands of lines). 89 of 101 `@skip` tags are `non-goal:*`.
- Things declared non-goal/unscheduled in those tags and **confirmed failing** on the release binary
  (`docs/reviews/2026-12-21-claude/QA_common_postgres_sql.sql` → `.txt`): `JOIN … USING`,
  `UPDATE … FROM`, `DELETE … USING`, updating a PK column, `split_part`, `to_char`, `format`,
  `regexp_replace`, `age`, `ascii`, `INTERVAL` literals/arithmetic, row constructors, writable CTEs,
  `SIMILAR TO`, `ROLLUP`, `LATERAL (SELECT …)`, `> ALL (subquery)`, `ALTER TABLE … ADD CONSTRAINT /
  ALTER COLUMN / RENAME TO`, unnamed `CREATE INDEX ON t(col)`, expression and partial indexes,
  `percentile_cont … WITHIN GROUP`. `docs/postgresql-compatibility.md` does not mention
  `DELETE … USING`, `ALTER COLUMN`, `ADD CONSTRAINT`, `RENAME TO`, `split_part/to_char`, expression/
  partial indexes, `ROLLUP`, `SIMILAR TO`, row constructors or writable CTEs at all (grep counts 0).
  README.md:33 "Keep your PostgreSQL tools" / "PostgreSQL wire-compatible" oversells this.
- Skip-tag hygiene at MS-0023 close (commit 39d3ffc): 16 `@skip[planned:ISS-bkqg|ISS-hxbe]` tags
  pointing at issues closed "done" were re-labelled to `non-goal:*` or to `planned:ISS-0023`
  ("Extension framework & isolation", P3, no milestone) — INTERVAL arithmetic, LATERAL subqueries,
  `regexp_match` now hang off an unrelated catch-all. Scope was shed without touching the score.
- ORM "suites" (`scripts/verify-orm-compat.py:217-268`): 50 hand-picked classes of
  `sqlalchemy.testing.suite` with a custom `Requirements` class opening 13 capabilities
  (`:135-190`); log: `sqlalchemy-upstream 416 passed 63 skipped`; excluded classes include
  `ComponentReflectionTest`, `HasTableTest`. The rest is 41 hand-written checks (ORM 12, Drizzle 9,
  sqlx 6, psql 9, psycopg 5).
- Differential comparator blind spots (`scripts/verify-pg-compat.py:262-332`), reproduced without
  servers by `QA_comparator_blind_spots.py`: int/float/numeric collapse to one `NUM` kind (type
  differences invisible — DIFF-12 `AVG(int)` had to be found by a separate audit); affected-row
  counts never compared; column names/types never compared; two errors with different SQLSTATEs
  agree unless the step carries `@sqlstate` (150 statements do); floats rounded to 9 absolute
  decimals. Docstring says "exact type- and value-preserving".

### QA-4 (P1, CONFIRMED) — Test depth is concentrated in the storage core; SQL frontend/executor is thin
`cargo xtask count-lines`: `rizzdb-sql` 13,412 production / **819** test lines; `rizzdb-exec` 29,036
/ 2,831; `rizzdb-index` 14,352 / 1,635; vs `rizzdb-txn` 40,760 / 46,006, `rizzdb-log` 14,695 /
16,227. Example: `crates/rizzdb-exec/src/window.rs` (1,284 lines, commit 4166e8f, +3,777 lines in
one commit) has 0 `#[test]`; its evidence is a 219-line curated `tests/pg_regress/window.sql`
(26 statements × 2 layouts, live-PG only in compat-smoke/nightly) + 58 lines of spill test + 5
SQLAlchemy tests. (My 16 hand-checked window probes were all correct except unsupported `EXCLUDE`,
so this is a risk statement, not a defect.) The independent model (`tests/model`, 6.9k lines)
covers the typed-AST single-table surface and MVCC histories, not SQL; in-repo SQL-vs-SQLite
differential is 10 portable templates over 2 fixed tables, 14 seeds × 18 queries × phases nightly
(`crates/rizzdb-query/tests/diff/sql_oracle.rs:9-20`); SLT corpus is 765 lines. Branch-coverage
baseline (ISS-stkb) excludes `rizzdb-sql`, `-query`, `-server`, `-index`, `-core` entirely.

### QA-5 (P1, CONFIRMED) — "Continuous/weekly" fuzzing and mutation testing have never completed in CI; MS-0033 criterion 4 was marked MET anyway
- `gh api .../workflows/fuzz-weekly.yml/runs` → `total_count: 0`. The coverage-guided libFuzzer
  workflow has never executed (scheduled or manual). When it does: 120 s per target
  (`fuzz-weekly.yml:16`). Committed corpus: 58 files across 12 targets (2–18 each).
- MS-0033 exit criterion 4 ("All fuzz targets … run in scheduled weekly sharded coverage-guided
  fuzzing with 0 open crashes") is recorded **MET** on the strength of the 5 s smoke and the
  workflow file existing (`docs/milestones/0033-...:112-116`).
- `test-strength-weekly.yml`: 1 run ever, `cancelled` (2026-12-20, 45-min timeout). Mutants job
  ends `|| true` (`:107`) and targets 5 files. The recorded baseline (ISS-stkb) is 226 mutants in 5
  files: **51.77 % killed before triage**, `rizzdb-store/src/blobs.rs` 0/60 killed at 97.6 % line
  coverage, `rizzdb-exec/src/meter.rs` 1/14 — i.e. the project's only mutation data says line
  coverage overstates assertion strength by a wide margin; it was patched for those 5 files only.
  The "10/10 injected defects caught" audit used gross defects chosen by the agent that wrote the
  tests (e.g. "omit `sync_data()`").
- Fuzz harness quality itself is good (CRC re-patching so mutants pass checksums:
  `crates/rizzdb-txn/src/testing/fuzz.rs:980-1065`).

### QA-6 (P1, CONFIRMED) — Headline "beats PostgreSQL" benchmark is not apples-to-apples and violates the project's own measurement rule
`docs/positioning.md:70-74` cites `docs/experiments/eshop-crossdb-results.md` ("outperformed
PostgreSQL 16 on 6 of 7 scenarios … 3.7× faster HTAP"). That run: GitHub `ubuntu-latest` shared
runner (AGENTS.md: "measure on a dedicated bench host"), `products=2000 users=2000 orders=6000
ops=200`, one run, sub-millisecond p50s; PostgreSQL is a `postgres:16` **Docker service container
reached through a published port** (`.github/workflows/eshop-crossdb.yml:29-41`) with default
config, RizzDB a native process on loopback. The claimed gaps (0.1–0.4 ms) are the size of the
Docker port-forwarding overhead. The doc discloses the SQLite in-process asymmetry but not this
one; positioning.md also drops the fact that SQLite won 6 of 7 by 5–20×. PostgreSQL 16 is three
majors behind the PG 19 used for correctness. `bench.yml` (the dedicated-host path) has failed its
last 8 runs (2026-12-17/18).
- `pg-extensions-eval.md` is better (same Docker limits, versions listed, losses shown —
  `pg_mooncake` wins 3 of 4 HTAP queries) but is a 2-vCPU "diagnostic" devbox with default PG
  settings, and "judged relevance NDCG@10 1.0000" is graded by a term-presence/TF rule in the
  bench script (`scripts/bench/pg_extensions_bench.py:518-560`) over 10 queries on synthetic product
  names — BM25 satisfies it by construction. Not a relevance evaluation.
- Guardrail check: no demo/benchmark table or column names special-cased in engine crates (grep of
  `rizzdb-{core,log,lsm,store,index,txn,sql,query,exec}/src`; hits are test modules and the fuzz
  catalog in `rizzdb-sql/src/lib.rs:207`). HOLDS as far as grep can tell.

### QA-7 (P2, CONFIRMED) — `SELECT … FROM t FOR UPDATE` does not parse; documented examples fail
Release binary, `psql` (`docs/reviews/2026-12-21-claude/QA_userguide_probe.sql` → `.txt`; CI numbers in `QA_ci_run_stats.txt`):
- `SELECT id FROM products FOR UPDATE;` → `ERROR: invalid query: unexpected trailing token
  Some(Ident("UPDATE"))`; same with `SKIP LOCKED`. Works with an alias, `WHERE`, or `ORDER BY`.
  Cause: `parse_optional_alias` (`crates/rizzdb-sql/src/parser.rs:1812-1822`) takes any identifier
  not in `is_clause_keyword` (`:5185-5231`) as a table alias, and `FOR` is not in the list. Every
  FOR UPDATE test has a WHERE/ORDER BY (`tests/pg_isolation/for-update-locks.spec`), so 4,370 green
  checks never try the canonical form. Not in docs/issues or the difference catalogue.
- `docs/user-guide.md:135` (`USING BITMAP (…, specs.color)`) and
  `docs/postgresql-compatibility.md:80` (`json_col.path`) → `expected RParen, found Some(Dot)`;
  real syntax is `USING BITMAP (specs)`.
- `docs/user-guide.md:189` `COMPACT;` → `expected identifier, found None`; needs
  `COMPACT TABLE <name>`.
- README Quick Start: runs as written (CREATE TABLE/3 indexes/BM25 query). CLI flag table matches
  `--help`; `verify --data … [--json]`, `BACKUP TO`, `..` rejection, scrub metrics all work.

### QA-8 (P2, CONFIRMED) — Push gate lets regressions through routinely; main is nightly-red about half the time
Last 100 `nightly.yml` runs: 37 success, 55 failure, 8 cancelled (scheduled: 2 success / 10
failure). Failing jobs in the 30 most recent failures: `full` 20, `storage-column` 20, `lsm-tiny`
19, `real-fs-crash` 3, `orm-compat` 3, `pg-compat` 2. Sampled logs are real regressions, not flakes
(e.g. `crash_loop::multi_writer_crash_loop_recovers_every_time`, `sql::spill::aggregate_spills_…`,
`sqlstate_doc_parity`). Push CI: 242 success / 4 failure / 7 cancelled, median 3.0 min
(`PROPTEST_CASES=32`, `RIZZDB_SEED_CAP=1`), 20–49 pushes to `main` per day, each green push
auto-deploys the production demo (240 deploys in 8 days). The nightly does its job; the point is
that "green CI" on a given commit means little, and nothing blocks on nightly.

### QA-9 (P2) — Living docs stale or inconsistent
- `docs/testing.md:97`: "curated pg_regress (33 files …) … pg_isolation (7 specs)"; actual 42/8
  (`postgresql-compatibility.md` and CI log).
- Scripts still say PostgreSQL 16 in docstrings (`verify-pg-compat.py:313,1331`,
  `sqlancer_oracles.py:4,200,322,890`, `pg_regress_runner.py:4,390`) while running PG 19.
- `docs/testing.md:87` "Continuous Fuzzing" (see QA-5). README "`#![deny(unsafe_code)]`" is a
  workspace lint, not a crate attribute (substance true, below).

---

## Claim-by-claim table

| # | Claim (where) | Verdict | Evidence |
|---|---|---|---|
| 1 | Pure safe Rust, `deny(unsafe_code)` (README) | TRUE (substance) | `Cargo.toml` `[workspace.lints.rust] unsafe_code = "deny"`; all workspace crates `[lints] workspace = true`; only `unsafe` is `rizzdb-bench/src/peak.rs:78-170`; xtask "unsafe confined to peak.rs ok (500 files)". `deny` not `forbid`; `fuzz/`, `tools/standing-driver` outside workspace lints. |
| 2 | Strict acyclic crate hierarchy enforced by xtask (architecture.md:32) | TRUE | `tools/xtask/src/lint/deps_rules.rs:148-284`; run: "dependency direction ok (141 edges; fixture: 29/29 flagged)". |
| 3 | Fuzz harnesses across SQL, pgwire, all on-disk decoders (README) | PARTLY | 12 targets exist and are well built; effort = 5 s/target nightly; libFuzzer weekly never ran (0 runs). |
| 4 | loom/shuttle over production primitives (README) | TRUE | `rizzdb-txn/src/lsm_publish_loom.rs` drives real `Publisher`; `_must_fail` twins; 40+ loom tests in nightly log. |
| 5 | Randomized MVCC reference-model histories (README) | TRUE | `tests/model` independent evaluator; random master seed per run (`tests/seed/src/lib.rs`). Shares `Value::sql_cmp` and the binder with the engine. |
| 6 | SQL differential vs PostgreSQL and SQLite (README) | PARTLY | Real oracles; PG side curated + fixed seed, SQLite side 10 templates (QA-2/3/4). |
| 7 | Crash/fault simulation: bit rot, ENOSPC, torn writes, I/O errors (README) | TRUE | `rizzdb-log/src/sim.rs` (dir-entry durability, sector-torn writes, failed-sync semantics); crash-at-every-op loops. |
| 8 | ≥1M-op nightly sim (testing.md) | TRUE, weak | 18 crash-restarts per 1M ops (QA-2). |
| 9 | ≥1,000 SIGKILL + LazyFS cycles, 0 lost commits (testing.md) | TRUE, weak | 3 commits/cycle, 40 s total, fixed seeds. LazyFS really ran (not skipped). |
| 10 | SQLancer TLP/NoREC/DQE, SQLsmith, Hermitage + Elle (testing.md, compat doc) | PARTLY | In-house Python look-alikes, ~410 queries, fixed seed; Elle 80 txns. |
| 11 | ORM suites (README, compat doc) | PARTLY | 50 selected SQLAlchemy classes + 41 hand checks. |
| 12 | PCI 87.1 % (compat doc:109, roadmap) | MISLEADING | Hard-coded self-assessment. |
| 13 | NDCG@10 1.0000 "judged relevance" (pg-extensions-eval, roadmap) | MISLEADING | Rule-based grader in the bench script, 10 synthetic queries. |
| 14 | "Outperformed PostgreSQL 16 on 6 of 7" (positioning.md) | NOT APPLES-TO-APPLES | QA-6. |
| 15 | Compatibility matrix (compat doc) | PARTLY | Supported rows hold where probed; common unsupported features unlisted; `json_col.path` FALSE. |
| 16 | User-guide CLI flags | TRUE | `--help` matches table. |
| 17 | README Quick Start | TRUE | Ran verbatim. |
| 18 | `SELECT … FOR UPDATE [NOWAIT\|SKIP LOCKED]` supported (user-guide:78, compat doc) | PARTLY | Fails without WHERE/ORDER BY/alias (QA-7). |
| 19 | Weekly mutation/coverage (testing.md:85,115) | PARTLY | 1 run, cancelled; `\|\| true`. |
| 20 | Nightly ASan/TSan/Miri wired | TRUE | Jobs ran green in 50771456998 (fast-tier tests of 5 crates only). |
| 21 | pg-compat/ORM "0 failures enforced", `--require` | TRUE | No `continue-on-error`, no retries, no `\|\| true` except mutants; 1 `#[ignore]` in the repo. |

## Process and records
- `scripts/records.py check` → `records: 643 ok (suggestions: 0 open)` (0.25 s).
- Throughput: 449 issues closed in 18 days, 298 closed the day they were created, 363 within one
  day; 98 ADRs; 42 milestones. Suggestion triage is real (commit 39d3ffc applies 4 entries with
  code changes), but closed entries are deleted from the file, so the triage record lives only in
  git history.
- Do the records pay for themselves? Partly. They preserve honest NOT MET verdicts and make P0
  history auditable — that is how QA-1 could be established at all. But MET verdicts are written by
  the agent that did the work minutes after doing it, evidence is "CI run N is green", and the
  criteria are mostly "suite X passes" where X was authored in the same issue (MS-0023 criteria 1–5,
  MS-0033 criterion 4). That is paperwork-shaped assurance: it proves the process ran, not that the
  feature is correct. Same-day issue closure at 25/day leaves no soak time between "implemented" and
  "verified".

## Code-health indicators (engine crates, non-test code, comments stripped)
- 189,889 non-blank production lines in 12 engine crates. `.unwrap()` 5 (lint `unwrap_used = deny`
  works), `.expect(` 1,111, `panic!` 65, `unreachable!` 180, `todo!/unimplemented!` 0,
  `debug_assert*` 229, numeric `as` casts 1,791 (lsm 519, exec 330, index 286, core 210),
  `#[allow(...)]` 239 (91 `too_many_arguments`, 63 `disallowed_methods`, 68 cast lints). 0
  TODO/FIXME. `clippy::all = deny` + `unwrap_used`/`todo`/`dbg_macro`; no `expect_used`,
  `indexing_slicing`, `arithmetic_side_effects` or `cast_*` lints at workspace level
  (`Cargo.toml` `[workspace.lints.clippy]`), so `expect`/`as`/slice indexing are the unguarded
  panic surface. User-input-adjacent examples to hand to the SQL/server reviewers:
  `rizzdb-server/src/protocol.rs:2309-2327` (savepoint stack `expect`s), `copy.rs:925`
  (`u16::try_from(i).expect("columns fit in u16")`), `wire.rs:1118`.
- A 29-statement hostile battery (overflow, huge repeat/generate_series/string_agg, extreme window
  frames, regex backtracking, runaway recursion, 10^10-row cross join) produced clean errors or
  timeouts and the server stayed up at 85 MiB RSS — resource bounding is solid.
- Largest files: `rizzdb-sql/src/parser.rs` 4,837, `rizzdb-core/src/types.rs` 4,823,
  `rizzdb-server/src/protocol.rs` 3,809, `rizzdb-sql/src/ir.rs` 3,702, `rizzdb-txn/src/txn/ddl.rs`
  3,250.
- Dependencies: 144 packages in `Cargo.lock`, ~17 third-party crates under `rizzdb-txn`; duplicates
  only `rand*`/`getrandom`/`syn`/`windows-sys`. Lean.
- Iteration cost: release server build 1m45s incremental; push CI median 3.0 min; nightly 20 min.
  `RowStorage::Reference` is `testing`-only; I found no abandoned parallel subsystem.

## What looked solid
SimVfs model; crash-at-every-operation suites; loom with must-fail twins; shuttle over
`EngineInner`; xtask lints with fixtures; random-by-default seeds with printed reproducers in Rust
tests; no retries/ignored tests/`continue-on-error`; CRC-aware fuzz harnesses; nightly failures
are investigated and fixed; honest NOT MET verdicts; lean dependency set; server robustness under
hostile SQL.

## Covered / not covered
Covered: all 11 workflows and 1,000 recent runs; logs of one full green nightly and 6 failed
ones; test-tier sampling in txn/log/lsm/query/bench; model, seed, sim, fuzz, loom sources; all
compat scripts' selection and comparison logic; README Quick Start and ~60 user-guide/compat
statements on the release binary; positioning + 2 experiment docs + their harness/workflow;
milestones 0023/0028/0029/0032/0033 and ~10 issues; records check; code-health counts.
Not covered: running any Rust test suite, cargo-mutants, or a live PostgreSQL (none installed);
`engine-comparison.md`, `perf-audit-2026-12.md`, `comparison-table.md` in detail; shuttle tests
and `verify-blackbox.py` internals; `web/`; deploy-demo workflow internals; ADR-vs-code
contradictions (only ADR-0028/0041/0077 spot-checked); history beyond the 50-commit shallow clone.
