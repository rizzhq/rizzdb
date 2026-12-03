# Phase 30b — log

Spec: [phase-30b-self-driving-engine.md](../phase-30b-self-driving-engine.md).

## Spec review

Written and reviewed by the coordinator (the user's instruction for P3), against a read-only
survey of the code at `c922947`. One round.

| # | Finding | Resolution |
| --- | --- | --- |
| 1 | The draft returned a background failure as the stall error's "source"; `Error::WriteStalled` has only `table` and `reason` | A `cause: Option<Box<Error>>` field, listed under "Contract changes" |
| 2 | The draft used `Instant`; the engine's time is `Clock`/`MonoTime`, and waits need `Clock::on_advance` to be deterministic on a test clock | Types changed; the pool registers with `on_advance` |
| 3 | The draft assumed the handover's notification covers every coverage change `wait_until_covered` waits for; not verified | The item lists the notify sites and adds the missing ones |
| 4 | A crash campaign with background threads is not reproducible by seed | The campaign stays under `Manual`; 50 extra seeds run with `Background` |
| 5 | The default changes who does the work in a stall (the committer helps only without an executor) | Stated as a contract change |
| 6 | Items 1–8 edit files Phase 29c regroups | They start after 29c; items 9–12 may start now |

## Implementation notes


### Items 9–12 (2026-11-28)

Implemented in one session on `main` at `91aef57` and after: commits `a49bc3f`, `10a03d2`,
`1be0fd4`, `78f05f2` (items 9 and 12), `f79b554` (item 10), `75e8473` (item 11). Only
`crates/rizzdb-bench/` and `scripts/` changed; no engine crate. Every claim below rests on
local checks only (no CI run, nothing launched in GCP, the gateway not called or deployed).

**Item 9 (full-result cross-check, cold queries).**

- `eshop-analytics --results R` writes `R/q{1,2,3}.rizzdb.csv` (`eshop::write_results`,
  `result_csv`: Q1 `sum`, Q2/Q3 `category,sum`, sums in cents, one row per line) and, with
  `--csv`, `duckdb-results.sql` (`eshop::duckdb_results_sql`): three `COPY (…) TO
  'R/qN.duckdb.csv' (HEADER)` statements in the same shape, run once after the timed passes,
  so the timed DuckDB queries are P2's unchanged. `AnalyticsReport` gains `results`
  (`QueryResults`, whose `Debug` prints row counts only, since the report is printed with
  `{:#?}`) and `cold_prior_reads`.
- `timed_queries`: each cold query runs on an engine opened for it after its own page-cache
  drop; the warm runs follow on one more open after one untimed pass of each query (as before,
  every query had run once on the open before its warm runs). `caches_dropped` is true only if
  all three drops worked.
- `scripts/bench/compare-results.py LEFT RIGHT [--ordered]`: headers equal; integers and
  strings exact; floats (or an integer against a float) with relative tolerance 1e-9; rows in
  file order with `--ordered`, else both sides sorted and walked together (a missing row is one
  difference, not every row after it). Exit 0 equal, 1 different, 2 usage or file error. None
  of Q1–Q3 has an `ORDER BY`, so the startup script compares them sorted.
- Startup script: `suite_analytics` passes `--results "$OUT/analytics-results$sfx"` (the CSVs
  are uploaded with the run) and fails the run unless the report says `caches_dropped: true`;
  `duckdb_side` runs each cold query in a fresh CLI process after its own drop (the section
  header is now `== cold threads=N qI`; readers of `duckdb.txt` must follow), exports the
  results, and runs `compare-results.py` per query; a difference or a missing file fails the
  run. `crosscheck.txt` now holds the script's output (`equal: N rows …`) instead of three
  scalars.
- Local end to end (release build, 200 000 lines, the real DuckDB v1.1.3 download checked
  by SHA-256, only `gcloud`, `sync` and `time` stubbed): Q1 1 row, Q2 500 rows, Q3 419 rows,
  all equal.
- Tests and what they failed with before the change:
  `each_cold_query_runs_on_a_freshly_opened_engine` (the field measured in the old structure
  first): `cold_prior_reads [0, 1, 2]`, expected `[0, 0, 0]`; a first version that read the
  block cache's held blocks passed before the change (the bulk column scans do not go through
  the block cache), so it reads `column_blocks_read` plus cache lookups.
  `analytics_writes_each_query_s_full_result_as_csv`: did not compile (no `write_results`,
  `results`, `duckdb_results_sql`). `scripts/tests/compare_results_test.py` (16 cases: equal,
  another order, `--ordered`, float within and beyond tolerance, integer against float,
  integers exact beyond 2^53, strings, missing row, extra row, changed value, header, empty,
  missing and empty file, usage): the script did not exist; mutation probes each fail it
  (tolerance 1e-3: 1 failure; no sort: 1; integers compared as floats: 1; no row-count line:
  2). `scripts/tests/gce_startup_test.sh`'s item-9 cases against `1be0fd4`'s script:
  `duckdb-ok` 4 checks, `results-differ` 5, `row-missing` 4, `rizzdb-missing` 4,
  `export-fails` 4 failed.

**Item 12 (startup script).**

- `die MESSAGE` (failures.txt, status `failed`, upload, VM delete, exit) for: the DuckDB
  download, its SHA-256 check (`DUCKDB_SHA256`, the zip's hash
  `efd0fccd…acf43`; verified locally: a fresh download hashes to it, and the
  `duckdb-install.txt` it produces hashes to the `ccc5211f…` that `runs.tsv` records for P2's
  runs), unzip, the load, every query process, the results export, a page-cache drop, fio
  (an exit or an output without the p50) and the upload (tried twice). `upload`, `finish` and
  `die` are defined before the dry-run branch; `finish`'s own upload is best effort (an upload
  failure is already recorded, and `die` must not recurse). A measured command that exits
  non-zero is still recorded and the suite goes on (`partial`), as before.
- `fio_flag` became `fio_p50_us` (always a figure now), so the three shellcheck exemptions
  left "for Phase 30b" go; the SC1091 one stays with its reason.
- The fallback clone passes neither token as an argument (as item 11's bootstrap): curl
  `-H @<(printf …)`, git `GIT_CONFIG_COUNT/KEY_0/VALUE_0` with an `http.extraheader`
  (Basic `x-access-token:…`, the form `actions/checkout` uses). Checked locally: curl sends the
  header from the descriptor; git reads the variable. Not checked against GitHub.
- `python3` added to the VM's packages (the comparison). The script gains a library mode
  (`RIZZDB_STARTUP_LIB=1`: define the functions and return) and path variables (`NVME`,
  `DUCKDB_DIR`, `DROP_CACHES`, `TIME`, `COMPARE`) that the self-test reassigns after sourcing;
  no environment knob reaches a VM run.
- Test `scripts/tests/gce_startup_test.sh` (94 checks; run by `check-scripts.sh`): stubs of
  `gcloud`, `curl`, `fio`, `sync`, `time` first on PATH (checked before each case), a fake
  DuckDB CLI in a zip; cases fio ok / failing / without p50, upload failing twice, download
  failing, SHA mismatch, load, a cold query, the page-cache drop, the results export, results
  equal / different / a row missing / RizzDB's file missing, no token in the clone's
  arguments, and every suite's dry run. Against the pre-phase script (with only a
  library-mode `return` added so it can be sourced) every failure case failed (the old script
  exits 0 without a status): download 4, fio 4, fio without p50 4, load 4, drop 4, query 4,
  SHA 4, upload 6, no-token 2.
- **Incident (local only):** the first probe sourced the pre-phase script unmodified; it has
  no library mode, so its VM setup ran in this development container (`apt-get install` of
  its packages, `/var/rizzdb-run` created) and stopped at `mkfs` (no such device); `gcloud` and
  `curl` were the stubs, so nothing reached GCP or the metadata server. `/var/rizzdb-run` was
  removed; the installed packages stay. The self-test now refuses a script without
  `RIZZDB_STARTUP_LIB`.

**Item 10 (seeds, per-window counts).**

- `EshopReport` gains `seed` and `window: WindowCounts` (flushes `LsmStats::flushes`,
  compactions `LsmStats::compactions`, checkpoints `task_checkpoints + help_checkpoints`, the
  e-shop tables' `Engine::version_count` sum at the window's start and end), sampled with the
  other counters at the window's ends (`--ops` mode: the whole run). `verdict()`: `steady`, or
  `not steady (no checkpoint[, no compaction])`. `render` prints `seed: N` and the window line
  right after the headline (the headline is unchanged, `half_rate` still parses it).
- **Differs from the spec:** GC passes and WAL bytes retained are not in the report: the
  engine's statistics expose neither (`gc()` returns per-pass `GcStats` but nothing counts
  passes; `RetentionStats::over_budget_passes` counts only over-budget ones; the retained WAL
  is internal). The line says so (`WindowCounts::NOT_EXPOSED`); item 4's GC task and item 6's
  events are where they can come from. `CheckpointStats::installs` was not used for
  checkpoints: it also counts flush installs and lease extensions. An explicit
  `Engine::checkpoint()` is not counted (the measured run makes none). The run has one
  measuring window, so "per window" is one line per run.
- Seeds: the CLI already takes `--seed` (default 1, which P2's three launches all used). The
  startup script's new suite `p3-close` runs per seed 1, 2, 3: commit-disk on both disks with
  and without preallocation, `eshop-nvme-sN` and `eshop-half-nvme-sN` (`--seed N --seconds
  120`), `wa-lsm-100-sN` (600 s at 100 commits/s, a checkpoint every 10 s, `--seed N`); fio
  once before, the analytics comparison once after. `eshop_half` passes extra arguments.
  The 120 s is P2's, a placeholder until item 14 sets the duration from a local run.
- **For item 14 / the coordinator:** P2's criterion-6 commands are `wa_runs`; their equal-work
  runs (`wa-eq-100`, 600 000 commits at 100 commits/s, 6 000 s each) do not fit three times
  into the gateway's 4 h run limit, so `p3-close` runs `wa-lsm-100` per seed (step 2's "at 100
  commits/s over a run in which a checkpoint fired"). Step 3's current DuckDB release is not
  in the suite: `duckdb_install VERSION SHA256` takes it, but its hash is not pinned (v1.5.6 is
  the newest `duckdb_cli-linux-amd64.zip` found on 2026-11-28 by probing release URLs; the
  GitHub API answered 403 here). The suite's total is estimated at about 1 h 40 min.
- Tests and pre-change failures: `eshop::tests::a_window_without_a_checkpoint_or_a_compaction_is_not_steady`
  (did not compile before; the mutant `steady = compactions > 0` fails it);
  `the_report_counts_the_window_s_maintenance` (did not compile before): one client, no
  executor, so deterministic (3 of 3 runs equal; also under `RIZZDB_STORAGE=column` and
  `RIZZDB_LSM_TINY=1`): with tiny LSM settings 857 flushes, 241 compactions, 0 checkpoints, "not
  steady (no checkpoint)", the counts equal the statistics' change around `run`; with the
  standard ones 0/0/0, "not steady (no checkpoint, no compaction)". A steady window is only the
  unit test's: a checkpoint inside an `--ops` window needs the checkpoint task (items 1–8).
  `gce_startup_test.sh`'s seed checks failed against `78f05f2`'s script (3 per seed).
- Goldens: the analytics plans' golden (`analytics_plans_are_unchanged`) is untouched (the
  query definitions did not change); no golden holds the e-shop report's text.

**Item 11 (gateway).**

- `session()` gives each thread its own `AuthorizedSession` (made on first use, with
  `refresh_timeout`); every outbound request goes through `call()` with `TIMEOUT = (10, 60)`
  (connect, read), below gunicorn's 120 s worker timeout. Found on the way: google-auth
  2.35.0's `AuthorizedSession.request` already applied an implicit 120 s default (checked in
  the pinned wheel's source), equal to gunicorn's timeout, so a hung call ended in a killed
  worker rather than an error. The bench key cache takes a lock.
- The bootstrap: curl reads the Secret Manager header from a descriptor, `git clone` gets
  the token from `GIT_CONFIG_*` (no credential in the URL, so no `set-url`).
- `cloudbuild.yaml.tmpl`'s step image is pinned by digest
  (`cloud-sdk@sha256:58661d3e…548`, the `slim` tag resolved from gcr.io on 2026-11-28), with
  the refresh command in a comment. **Not pinned:** the gateway's runtime image is built by
  `gcloud run deploy --source` with Google's buildpacks (no Dockerfile), whose base image this
  repository does not choose; the VM's boot image is the `debian-12` family (not a container
  image). Neither was changed. The pinned template was not deployed.
- Test `scripts/tests/gateway_test.py` (fake `flask` and `google-auth`; nothing is sent):
  every handler from four threads, then one session per thread and no session shared; every
  request with a timeout of at most 120 s and a bounded refresh; the bootstrap without
  `@github.com`, a Bearer header on argv or `$GH` on the clone line, plus `bash -n` and
  shellcheck of it; the template's images by digest. Against the old `main.py` all four
  failed (Secret Manager GET without timeout; one session served four threads;
  `x-access-token:$GH@github.com` in the clone; `cloud-sdk:slim`).

**Checks (local).** Before the code commits: `cargo fmt --all --check`, both clippy lines,
`scripts/check-disallowed.sh`, `cargo nextest run --workspace --profile ci` (1 336 passed at
`a49bc3f`'s tree, 1 338 at item 10's); `scripts/check-scripts.sh` with shellcheck (it is
installed in this container) before each script commit; `scripts/check-bench-plain.sh` at the
end. Not run: the full checks (default profile, tiny and column runs of the whole suite,
loom, docs, release clippy); the new bench tests ran alone under `RIZZDB_STORAGE=column` and
`RIZZDB_LSM_TINY=1`. A repository-wide grep printed one line of a file under `docs/reviews/`;
it was not read further or used.

### Items 1–3 (2026-11-29, lean mode from decision-log row 128)

**Item 1** (`0278fa4`). `crates/rizzdb-txn/src/executor.rs` (`Step`, `TaskName`, `Executor::spawn(name, task)`,
`TaskHandle::{wake, wake_at, stop}` and the added constructor `TaskHandle::with_wake`), `executor/pool.rs`
(`WorkerPool::new(n)` / `with_clock(n, clock, tick)`, `PoolStats`, `DEFAULT_TICK`; one leaf mutex, two
condvars through the loom switch), `executor/seeded.rs` (`SeededExecutor`, `testing`; built before the
cut and kept, no ADR 0011 amendment). `ThreadExecutor` is gone. The engine spawns with its task maps
unlocked (`spawn_into`). Tests: `executor::pool::tests::*` on a `SimClock` (tick once per tick, `wake_at`
and the earlier request replacing a later one, a wake during a step runs once more and never two steps
at once, round robin with one worker, stops and panics leave no task or timer, shutdown);
`maintenance_driver::an_idle_engine_steps_only_at_the_tick` (criterion 3: 4 tasks, exactly 40 steps over a
simulated second; the finished build and a dropped index's task left the pool; nothing after the drop);
`lsm_storage::a_held_storage_task_stalls_commits_until_the_timeout` on the `SeededExecutor`; loom
`loom_pool_wake_is_never_lost_without_the_tick` and its must-fail twin (45 loom tests). The model's
work counter is a mutex: with an atomic, loom reported the main thread reading 0 after its own store
of 1 (a loom artefact, not pool code). Under item 1 alone `stress::index_queries_under_concurrency`
took 172 s (index tasks woken only by the tick); item 3's rebuild wake addresses it.

**Item 2** (`28b51c0`). `Maintenance { Background { workers }, Manual, Executor(..) }` and
`maintenance_tick` in `EngineConfig` (`config.rs`), default `Background { workers: 2 }`: `open.rs` builds
the pool on the engine's clock, `Engine::drop` shuts an owned pool down after `stop_tasks`; WAL
preallocation `Auto` is on unless `Manual`. Every configuration without an executor states `Manual`
(scripted, 70 files; the bench keeps its behaviour, its e-shop configuration is item 13). Test:
`maintenance_driver::the_default_configuration_maintains_itself_and_committers_do_not_help`.

**Item 3** (`87145c2`). Wake sites: the commit after publishing, outside the section
(`Txn::commit_traced` → `wake_after_commit`: a written table's freeze mark, the checkpoint volume
crossed once per checkpoint step, `SpareMaker::spares_used` changed); freezes and installs set a per-table
mark (`LsmAuthority::note_storage_news`, under the table's locks) taken with no lock held after the
checkpoint task's step, a build step, `checkpoint()`, `checkpoint_flushing()` and `alter_table`; a storage
step's flush install and checkpoint request wake the checkpoint task; failing storage, checkpoint, build
and rebuild-backoff steps call `wake_at(retry_at)`; DDL spawns ready tasks. Tests:
`maintenance_driver::work_arriving_wakes_the_tasks_without_the_tick` (no tick, clock still: flushes,
checkpoints, spares remade, no help, then no step over an idle second) and
`a_failed_flush_retries_at_its_backoff_end_without_the_tick` (fails with the timer disabled).

**To be confirmed by the coordinator.** (1) `wake_at` carries an engine-clock time, but an executor
passed with `Maintenance::Executor` has its own clock (`WorkerPool::new` a `SystemClock` with another
origin): the engine calls `wake_at` only on its own pool, and a shared executor retries at its tick;
sharing the clock would need an interface change (not made). (2) Two wakes beyond the spec's list:
`rebuild_index` wakes the index's task, and a committer that starts to stall wakes the stalled table's
storage task (the budget rule's freeze has no other wake point). (3) Index tasks otherwise keep
`Progress` and the tick. (4) The WAL spare's failure backoff counts calls, so it now counts ticks.

### Items 4–8 and 13 (2026-11-29)

**Item 4** (`b12130f`). `retention.rs`: the GC task (`TaskName::Gc`, `StorageTask::Gc`) passes when `gc_interval` has
passed since the last pass ended and `(assigned_ts, registry releases, catalog version)` changed since the last pass
started; else `Idle` with a timer at the interval's end (own pool). `RetentionStats::{gc_passes, gc_versions_removed}`
count every `gc()`. An LSM table's versions leave in GC compactions, so `gc_versions_removed` counts the reference
authority's prunes only. Test `maintenance_driver::the_gc_task_prunes_versions_after_its_interval` (reference storage).

**Item 6** (`553ef10`). `events.rs`: `EventSink`, `Event::{TaskFailed, TaskRecovered, Closed}` only, `StderrSink`
(one line each; `Closed` without an error prints nothing), `EngineConfig::events`. Unit test `events_read_as_one_line`.

**Item 5** (`f238423`). Recorded before the step returns (I3): `storage_step` (further trees' compaction errors add to
`failures`), `checkpoint_step` (after releasing the checkpoint-run mutex), `wal_spare_step`, a build's retried attempt
and its `NeedsCheckpoint` failure. Cleared by a success of the same task: storage once no flush or compaction backs off
and no tree is corrupt; spare once `SpareMaker::failures()` is 0. `WriteStalled.cause`: the stalled table's storage
error, else the checkpoint's, else the last help error. GC cannot fail. Tests `background_errors::*` (flush with the
stall cause on a pool, compaction with the stall cause without an executor, checkpoint, spare). **Not done:** a panic
is not recorded (no `Error` variant fits; a new one is beyond the spec's contract list): the pool keeps its message.

**Item 7** (`954ffb5`; the build-handle race fixed in `2066969`). `Engine::close` / `shut_down` per "Close"; `Drop`
sends `Event::Closed`. A poisoned engine's close returns `Poisoned`. A finished build removes its own handle after
releasing the engine (the first version removed it with the engine held: a reopen right after a drop could find the
directory locked; seen once in `lsm_reads_unsettled_updates_completes`). Tests `engine_close::*`. **To be confirmed:**
after the close the reopen's orphan scan still finds the finished compaction's retired *inputs* (deleted at the next
install's cleanup, decision row 22's deferral, which `lsm.rs` and `manifest_log.rs` test); the test asserts that no
*output* is orphaned. A cleanup at close would empty the scan but change that tested behaviour (not made).

**Item 8** (`2066969`). `FlushStep::Busy`, `CompactStep::Busy` at the task `try_lock`s. `settle.rs`: stepping rounds
without an executor; with one, `note_step` after every task step and a work generation; settled answers the first
background error. Coverage waits: `RepControl::wait_for` on the index's condvar; notified by lifecycle stores and
attach (existing), a prune pass (new, `prune_index`), the close (existing) and a clock move (new hook in `Engine::start`).
A poisoned engine is seen at the next notification or the deadline. Tests `maintenance_driver::settle_runs_until_no_task_has_work`,
`a_coverage_wait_sleeps_until_the_clock_passes_its_deadline`, `lsm::tests::task_and_helper_steps_*` (Busy).

**Item 13** (`bb12ef1`, `12225b6`). `Engine::wal_retained_bytes` (segments × segment size). `eshop` on the default
configuration, settle and close timed after the run; window line gains GC passes and WAL bytes retained; the analytics
load on the default configuration (the GC task replaces its `gc()` calls) closes before the queries. Criterion 1:
`maintenance_driver::the_default_configuration_runs_unattended` (StdVfs, real clock, LSM sizes scaled down, ~4 s).

## Review of items 9–12, `high`, at 67c8fb2

Independent reviewer, own copy, no access to the notes above. Verdict: accept with changes;
no blocking finding, two major (a spec field left out without an amendment; the suite
against the close protocol). 59 mutants, 41 killed, 18 survive (2 equivalent). The token
mechanism was run against a local server while sampling every process's arguments: no token.

| # | Sev | Commit | Finding | Resolution |
| --- | --- | --- | --- | --- |
| 1 | Major | f79b554 | The window report lacks GC passes and WAL bytes retained (the engine exposes neither) and the spec was not amended | Spec amended (row 114): both fields come with items 4 and 13, where the engine gains the counts; item 10 is the rest |
| 2 | Major | 78f05f2, f79b554 | `suite_p3-close` has no current DuckDB beside the pinned one and runs `wa-lsm-100` instead of P2's equal-work commands | Protocol amended before any data (row 114): the equal-work run once (seed 1), `wa-lsm-100` per seed. Fix: the suite follows it; a second DuckDB version pinned by hash. Fixed in `cfb09dc` (v1.5.6; v2.0.x serve no CLI zip, see notes) |
| 3 | Minor | f79b554 | Window counts untested in seconds mode; zeroed window-start counts survive | Fix: a seconds-mode test whose window excludes the load. Fixed in `2eed144` |
| 4 | Minor | 1be0fd4, 78f05f2 | DuckDB failures rest on the CLI's exit status; warm paths untested; an empty cold step passes | Fix: `-bail`, one `Run Time` line asserted per query, stub cases. Fixed in `cfb09dc` |
| 5 | Minor | 78f05f2 | `caches_dropped` guard untested; a crashed `eshop-analytics` is blamed on the page cache | Fix. Fixed in `cfb09dc` |
| 6 | Minor | 10a03d2 | Type inferred from text (`007` = `7`, long decimals under float tolerance); two header-only files are equal | Fix: exact compare when both cells are plain decimals of equal text class; `--min-rows 1` from the startup script. Fixed in `1d7f050` (plain literals compare as text), `cfb09dc` |
| 7 | Minor | 10a03d2 | Unordered sort on exact floats can mis-pair (fails closed); overflow traceback; four untested paths | Fix: tests, overflow caught. Fixed in `1d7f050` |
| 8 | Minor | 75e8473, 1be0fd4 | Token-in-argv tests are text greps | Fix: run the clone block with stubs that record argv. Fixed in `cfb09dc`, `d07e1d9` |
| 9 | Minor | 1be0fd4 | Two immediate upload attempts, then the launch's data is lost | Fix: five attempts with backoff. Fixed in `cfb09dc` |
| 10 | Minor | 75e8473 | The VM boot image floats | Record the resolved image name in `host.txt`; not pinned (security updates), row 114. Done in `cfb09dc` |
| 11 | Nit | — | Survivors r2, r4, r5; hard-coded `/mnt/nvme` and `/usr/bin/time` | Fix r4, r5 and the paths; r2 and a real checkpoint in a window wait for item 13. Fixed in `2eed144` (r4, r5), `cfb09dc` (paths) |

### Fixes of the review of items 9–12 (2026-11-28)

One session on `main` after `f05bb5c`. Commits: `2eed144` (Rust tests), `1d7f050`
(`compare-results.py`), `cfb09dc` (startup script), `d07e1d9` (gateway test). Only
`crates/rizzdb-bench/`, `scripts/` and these docs changed. Nothing was pushed or launched,
the gateway was not called, and every claim rests on local checks only.

**Mutant ids.** The review names its survivors by id. The notes handed over define only the
Rust ones (r1–r13). The shell, compare and gateway ids (s5, s6, s14, s15, s19, c8, c9, c10,
c12, g6b, g10, s8c) are defined only in the review file, which was not read. They were mapped
to their rows: s* to rows 4, 5, 9 and 11, c* to rows 6 and 7, g* to row 8. Each row then got
tests and a broader sweep of my own mutants, all of them killed (below). Whether every
original id is among them is the coordinator's to check against the review file.

**Row 2 (`suite_p3-close`).** The suite follows the amended protocol. `wa-lsm-100-sN` runs per
seed. P2's equal-work pair (`wa_runs`' `wa-eq` and `wa-eq-100`, `--seed 1`) runs once, last;
`wa-eq-100` is the longest command. The analytics comparison runs against v1.1.3 and against
the current release (`RIZZDB_DUCKDB_CURRENT`).

- **The current release.** It is pinned as v1.5.6, SHA-256 `6e89deac…5d5e2f`. The zip was
  downloaded twice from
  `github.com/duckdb/duckdb/releases/download/v1.5.6/duckdb_cli-linux-amd64.zip`, and both
  copies have that hash.
- **Not obviously the newest: for the coordinator.** `git ls-remote` shows the tags v2.0.0
  and v2.0.1, and PyPI's newest `duckdb` is 2.0.1 (uploaded 2026-11-20). But both 2.x release
  URLs answer 404 for `duckdb_cli-linux-amd64.zip` and for every other standard asset name.
  The GitHub API and the release pages answer 403 here; `add_repo` was refused. So v1.5.6 is
  the newest release that serves the CLI zip at the official URL. Whether it counts as "the
  newest release" for the protocol is the coordinator's call.
- **Local end to end.** Release build, 200 000 lines, the real CLIs of both versions, only
  `gcloud`, `curl` (serving the downloaded zips) and `sync` stubbed. Q1 has 1 row, Q2 500,
  Q3 419: equal against both versions, 39 `Run Time` lines per log as expected. v1.1.3's
  `duckdb-install.txt` keeps P2's format and paths.
- **Not checked.** DuckDB 1.5.6 reading P2's 10 M-line load on the VM.

**Row 3 (r7).** `a_seconds_window_counts_only_its_own_maintenance`: seconds mode, tiny LSM;
the load itself flushes 7 times. Each window count is at most the change around `run`. Under
r7 the start counts are zero, so the window holds the load's flushes and the test fails.
Timing does not decide the outcome: the window lies inside the run, and the counters only
grow. It passed 200 of 200 runs at 8 in parallel, and alone under `RIZZDB_STORAGE=column` and
`RIZZDB_LSM_TINY=1`. On the existing code it passes (it is a mutant test). r7 is killed.

**Row 4 (DuckDB steps).** Every CLI process runs with `-bail`, through `duck_step`. A step
fails on a non-zero exit, on an `… Error:` line, or on a `Run Time` count other than its
queries' (1 cold, 9 warm, 15 extra, 0 for the load and the export).

- Checked locally on both real versions: a failing query prints a `Run Time` line too, and
  without `-bail` the next query still runs. So a count alone would not catch a failure;
  the error line and `-bail` do.
- Each step's SQL now goes through a file, not a pipe. A `die` at the end of a pipe runs in
  a subshell and would end only that subshell; the mutant `s-cold-pipe` shows it.
- New stub cases: warm and extra warm failing; cold, warm and extra empty; an error with
  exit 0 for cold, warm, extra and the load. The fake CLI logs its argv, and the test checks
  `-bail` on all 11 processes.

**Row 5.** `run_cmd` keeps the exit code in `LAST_RC`. `suite_analytics` fails with
`eshop-analytics exit N` before the page-cache guard. New cases run `suite_analytics` with a
fake `rizzdb-experiment`: crash, no drop, ok, and both DuckDB versions.

**Row 6 (`compare-results.py`).** The rule is in the docstring.

- Two plain literals are equal only when their texts are equal. So
  `12345678901234567.89` ≠ `…88`, `007` ≠ `7`, `1.0` ≠ `1.00`, `3` ≠ `3.0`: numerically
  equal but differently written decimals are different (fails closed). Both engines write
  integers canonically, which keeps Q1–Q3 exact.
- The 1e-9 tolerance applies when one side is in float form (exponent, inf, nan), or when
  `--float-columns` names the column. It is computed in exact decimal arithmetic.
- `--min-rows N` fails when either side has fewer than N rows. The startup script passes
  `--min-rows 1`, and the case `both-empty` checks it.

**Row 7.** The overflow is caught: a huge integer against a float is compared in decimals,
and a difference beyond the decimal range is reported as "cannot compare". New tests cover
the paths without one: mis-pairing under the tolerance (documented, fails closed), nan and
infinities, rows of different length, the 20-line cut, ordered extra and missing rows, a CSV
field over the limit, a file that is not UTF-8, `--help`, and the inclusive tolerance bound.

**Row 8 (tokens).**

- The startup script's clone is now `clone_repo`. Its case runs with a `PATH` holding only
  stubs (`curl`, `git`, `gcloud`) and argv-logging wrappers of the real tools (`jq`,
  `base64`, `bash`, `cat`, `mkdir`). The checks: no argv holds either token or the Basic
  header made of the GitHub one; curl got the Bearer header from `-H @FILE`; git got the
  Basic header from `GIT_CONFIG_VALUE_0`. No "command not found" appears, and no command in
  `clone_repo` is named by an absolute path.
- The gateway's bootstrap runs the same way in `gateway_test.py`
  (`test_the_bootstrap_runs_with_no_token_in_any_argv`), with `/opt/nexdb` replaced by a
  scratch directory. The clone's fake `gce-startup.sh` only prints a line.

**Row 9.** `upload` makes five attempts, sleeping 5, 10, 20 and 40 s between them through
`$SLEEP`, which the test stubs. Cases: all five fail (6 `cp` calls with the final one), and
two fail and then recover.

**Row 10.** `host_info` writes `image: $(md instance/image)` to `host.txt`. The image is not
pinned. The case checks the line against the stub's image name.

**Row 11.** `$MNT`, `$NVME`, `$PD` and `$TIME` replace every hard-coded `/mnt` and
`/usr/bin/time`. Every suite's dry run except `p3-close` is byte-identical to before apart
from the DuckDB lines (diffed). The self-test refuses to run measured commands while the
script hard-codes either path. r4 is killed by
`the_duckdb_results_sql_exports_the_compared_queries`, which checks the exported SQL against
P2's timed subqueries. r5 is killed by `the_window_counts_helper_checkpoints_with_the_task_s`,
on the new pure `lsm_maintenance`.

**Left alive.** r2 (one page-cache drop) and s8c survive. A stub cannot tell that the page
cache was dropped, and the review defers r2 to item 13. s8c is not defined in my notes; if it
is the drop as well, it stays for the same reason.

**What the new tests failed with before the fixes.**

- `the_window_counts_helper_checkpoints_with_the_task_s`: did not compile
  (`lsm_maintenance`).
- `the_duckdb_results_sql_exports_the_compared_queries` and
  `a_seconds_window_counts_only_its_own_maintenance`: pass on the old code, as mutant tests
  (r4 and r7 fail them).
- `compare_results_test.py`, 33 tests: 8 failed on the old script: unknown float column,
  differently written numbers, `--float-columns`, `--help`, the overflow (a traceback),
  long decimals, `--min-rows`, plain decimals within the tolerance.
- `gce_startup_test.sh` against `f05bb5c`'s script: 20 cases failed. Failing checks per case:

  | Case | Checks |
  | --- | --- |
  | both-empty | 5 |
  | clone | 5 |
  | cold-empty | 4 |
  | cold-error-exit-0 | 4 |
  | current-differs | 4 |
  | current-ok | 7 |
  | current-sha | 3 |
  | duckdb-both | 2 |
  | duckdb-ok | 5 |
  | equal-work-once | 3 |
  | extra-empty | 4 |
  | extra-error-exit-0 | 4 |
  | fio-ok (paths) | 1 |
  | host | 3 |
  | load-error-exit-0 | 1 |
  | paths | 1 (the measured-command cases were not run) |
  | upload-fails | 3 |
  | upload-recovers | 3 |
  | warm-empty | 4 |
  | warm-error-exit-0 | 4 |

  warm-fails and extra-fails passed on the old script; they are mutant tests.
- The new gateway test passes on the current `main.py`, as a mutant test.

**Mutation sweeps (mine, all on the new code).**

| Sweep | Killed | Survivors |
| --- | --- | --- |
| Rust r2/r4/r5/r7 | 3 of 4 | r2 |
| `gce-startup.sh` | 38 of 38, plus 2 leak mutants (an `xargs`, an absolute path) | none |
| `compare-results.py` | 26 of 29 | 3 equivalent: the string-kind guard, then simplified away; the nan and string sort positions, any total order pairs the same |
| Gateway bootstrap | 9 of 9 | none |

**Checks (local).**

- Before each code commit: `cargo fmt --all --check`, both clippy lines,
  `scripts/check-disallowed.sh`, `cargo nextest run --workspace --profile ci` (1 341 passed),
  and `scripts/check-scripts.sh` with shellcheck, which is installed here.
- At the end: `scripts/check-bench-plain.sh`.
- Not run: the full checks (default profile, release differentials, loom, docs, tiny and
  column runs of the whole suite).

**Planned time of `p3-close`.** About 3 h 30 min of the 4 h limit. The configured durations
sum to about 191 min (wa-eq-100 102, the 12 commit-disk runs 34, wa-lsm-100 30, the e-shop
13, wa-eq 10, fio 2). Estimates for the loads, the analytics comparison with two DuckDB
versions, and setup with the build add about 20 min. Each extra e-shop second that item 14
sets adds 6 s. The table is in [bench-gcp.md](../../../bench-gcp.md#suite-p3-close-phase-30b-close-measurement).

## Gate for items 9–12 (2026-11-28, local checks only)

Full checks on `9d49cd4`: default, tiny and column runs 1 397/1 397 each (1 skipped),
release differentials 114/114, 43 loom tests, doctests, release clippy, the measurement
build, the four single-crate checks, the script lint with shellcheck, and the crash campaign
with seeds 3600–3649 (300/300 runs).

One step failed: both `cargo doc` runs with `-D warnings`, on two intra-doc links from public
items of `rizzdb-bench` to the private `prior_reads` and `unit_rows` (added in the review
fixes). The following commit turns them into plain code spans; both doc runs and the per-push
checks (1 341/1 341) pass on it. The change is comment-only, so the other gate steps were not
repeated.
