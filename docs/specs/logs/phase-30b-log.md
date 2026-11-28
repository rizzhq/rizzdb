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
`crates/nexdb-bench/` and `scripts/` changed; no engine crate. Every claim below rests on
local checks only (no CI run, nothing launched in GCP, the gateway not called or deployed).

**Item 9 (full-result cross-check, cold queries).**

- `eshop-analytics --results R` writes `R/q{1,2,3}.nexdb.csv` (`eshop::write_results`,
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
  `duckdb-ok` 4 checks, `results-differ` 5, `row-missing` 4, `nexdb-missing` 4,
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
  (`NEXDB_STARTUP_LIB=1`: define the functions and return) and path variables (`NVME`,
  `DUCKDB_DIR`, `DROP_CACHES`, `TIME`, `COMPARE`) that the self-test reassigns after sourcing;
  no environment knob reaches a VM run.
- Test `scripts/tests/gce_startup_test.sh` (94 checks; run by `check-scripts.sh`): stubs of
  `gcloud`, `curl`, `fio`, `sync`, `time` first on PATH (checked before each case), a fake
  DuckDB CLI in a zip; cases fio ok / failing / without p50, upload failing twice, download
  failing, SHA mismatch, load, a cold query, the page-cache drop, the results export, results
  equal / different / a row missing / NexDB's file missing, no token in the clone's
  arguments, and every suite's dry run. Against the pre-phase script (with only a
  library-mode `return` added so it can be sourced) every failure case failed (the old script
  exits 0 without a status): download 4, fio 4, fio without p50 4, load 4, drop 4, query 4,
  SHA 4, upload 6, no-token 2.
- **Incident (local only):** the first probe sourced the pre-phase script unmodified; it has
  no library mode, so its VM setup ran in this development container (`apt-get install` of
  its packages, `/var/nexdb-run` created) and stopped at `mkfs` (no such device); `gcloud` and
  `curl` were the stubs, so nothing reached GCP or the metadata server. `/var/nexdb-run` was
  removed; the installed packages stay. The self-test now refuses a script without
  `NEXDB_STARTUP_LIB`.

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
  executor, so deterministic (3 of 3 runs equal; also under `NEXDB_STORAGE=column` and
  `NEXDB_LSM_TINY=1`): with tiny LSM settings 857 flushes, 241 compactions, 0 checkpoints, "not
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
loom, docs, release clippy); the new bench tests ran alone under `NEXDB_STORAGE=column` and
`NEXDB_LSM_TINY=1`. A repository-wide grep printed one line of a file under `docs/reviews/`;
it was not read further or used.

## Review of items 9–12, `high`, at 67c8fb2

Independent reviewer, own copy, no access to the notes above. Verdict: accept with changes;
no blocking finding, two major (a spec field left out without an amendment; the suite
against the close protocol). 59 mutants, 41 killed, 18 survive (2 equivalent). The token
mechanism was run against a local server while sampling every process's arguments: no token.

| # | Sev | Commit | Finding | Resolution |
| --- | --- | --- | --- | --- |
| 1 | Major | f79b554 | The window report lacks GC passes and WAL bytes retained (the engine exposes neither) and the spec was not amended | Spec amended (row 114): both fields come with items 4 and 13, where the engine gains the counts; item 10 is the rest |
| 2 | Major | 78f05f2, f79b554 | `suite_p3-close` has no current DuckDB beside the pinned one and runs `wa-lsm-100` instead of P2's equal-work commands | Protocol amended before any data (row 114): the equal-work run once (seed 1), `wa-lsm-100` per seed. Fix: the suite follows it; a second DuckDB version pinned by hash |
| 3 | Minor | f79b554 | Window counts untested in seconds mode; zeroed window-start counts survive | Fix: a seconds-mode test whose window excludes the load |
| 4 | Minor | 1be0fd4, 78f05f2 | DuckDB failures rest on the CLI's exit status; warm paths untested; an empty cold step passes | Fix: `-bail`, one `Run Time` line asserted per query, stub cases |
| 5 | Minor | 78f05f2 | `caches_dropped` guard untested; a crashed `eshop-analytics` is blamed on the page cache | Fix |
| 6 | Minor | 10a03d2 | Type inferred from text (`007` = `7`, long decimals under float tolerance); two header-only files are equal | Fix: exact compare when both cells are plain decimals of equal text class; `--min-rows 1` from the startup script |
| 7 | Minor | 10a03d2 | Unordered sort on exact floats can mis-pair (fails closed); overflow traceback; four untested paths | Fix: tests, overflow caught |
| 8 | Minor | 75e8473, 1be0fd4 | Token-in-argv tests are text greps | Fix: run the clone block with stubs that record argv |
| 9 | Minor | 1be0fd4 | Two immediate upload attempts, then the launch's data is lost | Fix: five attempts with backoff |
| 10 | Minor | 75e8473 | The VM boot image floats | Record the resolved image name in `host.txt`; not pinned (security updates), row 114 |
| 11 | Nit | — | Survivors r2, r4, r5; hard-coded `/mnt/nvme` and `/usr/bin/time` | Fix r4, r5 and the paths; r2 and a real checkpoint in a window wait for item 13 |

