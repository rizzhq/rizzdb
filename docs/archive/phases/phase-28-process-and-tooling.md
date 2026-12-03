# Phase 28 — Process and tooling (remaining items)

- **Status:** Implemented, item 7 open (2026-11-26; approved by the coordinator under delegation, decision-log row 78; closed by row 89)
- **Log:** `docs/archive/phases/logs/phase-28-log.md`
- **Plan section:** [P3 plan, Phase 28](../p3-plan.md#phase-28--process-and-tooling)
- **ADRs:** none (no architectural decision; tooling and documents only)
- **Gate for every claim in this phase:** local checks only. GitHub Actions refuses every job
  for billing until at least 2026-12-01 (run `45814372360`, checked 2026-11-26).

## Goal and exit criteria

The first half of Phase 28 (short CI, process rewrite, ADR audit; rows 67, 68, 72) is done. This
spec covers what the plan lists as remaining, plus the triage rows placed in P3 / 28.

1. **Checks are exact.** The loom command selects only loom tests and is warning-free under
   `-D warnings`; the release build of the workspace is warning-free; `cargo test --doc
   --workspace` runs at least one doctest that creates, writes, queries and reopens a database.
2. **Lints have fixtures and cover the scripts.** The slot rule has a fixture that proves it
   fires; the gateway and the startup script are linted by one script, and a workflow that runs
   it is committed.
3. **The crash campaign is a job.** One script runs the 300-run campaign; it has completed one
   full run whose summary is in the log; a hand-started workflow that runs it and archives its
   output is committed.
4. **No raw output in git that the bucket holds.** `docs/experiments/raw/` is gone from the
   tree; every removed file is verified byte-equal to the bench bucket's copy first, and a
   manifest in the repository lists each run and file with its SHA-256.
5. **Top-level documents state the present.** The README's status, thesis, workspace and
   milestones match the code and ADR-0035; RFC 0001 carries a historical banner;
   `Engine::open`'s documentation matches what it refuses.
6. **The standing comparison table is defined** (workloads, configurations, what is reported),
   before any of its data exists.
7. **First hosted runs** of every workflow this spec touches or adds, recorded with the fast
   job's duration. Blocked on Actions billing; see [Cut rules](#cut-rules). Until then the new
   and changed workflows are checked only for YAML validity and by running their commands
   locally.

## Scope

In: the seven criteria. Out: any engine behaviour change (the only `crates/` changes are
warning fixes, documentation and the doctest); implementing or running the comparison table
(Phase 30b builds the drivers and the close launch measures it); replacing the awk lints by
visibility (Phase 29, where boundaries move); a lint for "amends ADR N" notes (an open
suggestion-box entry, left for the user's triage).

## Design

### Check commands (criterion 1)

- **Loom.** Today `--lib loom` is a substring filter: of the 99 lib tests the loom build
  lists, it selects 43 loom tests and 6 `bloom` tests (measured 2026-11-26). Loom tests live in
  modules `loom_tests`, `loom_flag`, `loom_read_guard` and `lsm::publish::loom`; the last is
  renamed `loom_tests`, so one filter, `loom_`, selects exactly the loom tests. The command is

  ```bash
  RUSTFLAGS="--cfg loom -D warnings" CARGO_TARGET_DIR=target/loom \
    cargo test -p rizzdb-txn -p rizzdb-column -p rizzdb-lsm --release --lib loom_
  ```

  The item records the selected test list and its count (43 expected) in the log. To keep the
  filter exact, `check-disallowed.sh` gains a textual rule with a fixture: no `fn` or `mod`
  name under `crates/*/src` contains `loom_` preceded by an identifier character (a test named
  `bloom_x` would match the filter). The loom build has 16 warnings today (14 in `rizzdb-txn`,
  2 in `rizzdb-lsm`: dead code that only non-loom builds use, two unused variables); each is
  fixed by the narrowest `cfg` on the item, no blanket `allow`.
- **Release warnings.** The full tier gains
  `cargo clippy --workspace --all-targets --release -- -D warnings`, and
  `docs/development-process.md`'s definition of done names it (a decision-log row: the
  process document changes). It fails today in `rizzdb-lsm` (a variant constructed only under
  `debug_assertions`); the count in later crates is unknown until that is fixed. Findings are
  fixed the same way (the narrowest `cfg`). The `release-checked` profile has debug assertions
  on, so the debug clippy covers its code paths; it gets no separate lint run.
- **Doctest.** `rizzdb-query`'s crate example (` ```ignore `) becomes a compiling, running
  example on `SimVfs` (no files, nothing to clean up, and a reopen works on the same `SimVfs`):
  create an engine, create a table, commit rows, run one query, drop the engine (drop is the
  close), reopen, query again. If `rizzdb-log` is not yet a dev-dependency of `rizzdb-query`, it
  is added as one and the commit message says so.
- **`Engine::open` documentation** states exactly the refusals the function implements (the
  sentence in question is "`Unsupported` for an LSM component (Phase 13b)"). The item reads
  the function and rewrites the doc comment; if the *code* is what is wrong, that is a defect
  and a decision-log row places it in Phase 30a; it is not fixed here.
- **Committed Python cache** (`scripts/bench/gateway/__pycache__/`) is removed and
  `__pycache__/` is ignored.
- `AGENTS.md`, `docs/development-process.md` and `.github/workflows/ci.yml` carry the new
  commands in the same commit.

### Lints (criterion 2)

- **Slot-rule fixture.** `tests/fixtures/slot/reads.rs` with marked `// VIOLATION:` lines and
  the allowed forms (a `// slot:` marker on the line and on the line before, a test module).
  The awk program becomes a shell function, as the probe and dispatch checks are, and the
  script fails unless it reports exactly the marked lines.
- **Script lint.** `scripts/check-scripts.sh`: `bash -n` and `shellcheck` on
  `scripts/**/*.sh`, `ruff check` and `python3 -m py_compile` (to a temporary directory) on
  `scripts/bench/gateway/`. A missing tool is an error that names the install command
  (`pip install ruff shellcheck-py`), never a silent skip. **`shellcheck` is not installed in
  the cloud environment and the session may not install it** (the permission classifier
  refused, 2026-11-26). The script therefore takes `CHECK_SCRIPTS_SKIP_SHELLCHECK=1`, which
  prints `shellcheck: SKIPPED` on its last line and is the only way to pass without the tool;
  every local claim in this phase says "shellcheck not run", and the shellcheck result arrives
  with the first hosted run of `scripts.yml` (item 7) or once the user adds the tool to the
  environment's setup script (a suggestion-box line asks for it). Findings then are fixed in
  the phase that is open at that time.
- **`gce-startup.sh` runs only on a VM, so it gets no behavioural edit here.** In the new
  scripts and the gateway, `ruff` and `bash -n` findings are fixed, except those that are the
  defects triaged to Phase 30b (token in arguments, swallowed failures, timeouts, shared
  session), which get a `# noqa` naming Phase 30b and a line in the log.
- **When it runs.** Not per push: it runs when `scripts/` changes (`AGENTS.md` says so, with
  the tools in its setup line). CI: a separate workflow `.github/workflows/scripts.yml` (push
  to `main` on `scripts/**` and on itself, and `workflow_dispatch`) with one job: `shellcheck`
  is preinstalled on `ubuntu-latest`, `pip install ruff`, then `scripts/check-scripts.sh`.

### Crash campaign (criterion 3)

`scripts/crash-campaign.sh [FIRST_SEED] [OUT_DIR]` (defaults: seed 1, `target/crash-campaign`,
which git ignores) builds `rizzdb-experiment` with `--profile release-checked` and runs its
`crash` subcommand over the matrix of Phase 26 note 63: 50 seeds from `FIRST_SEED` ×
{reference, LSM, column-primary} × {0 %, 50 % `Async`}, `--rows 300 --iterations 2`, backup
stream on, with the flags the binary has today. Runs are sequential. It writes one output file
per run and a `summary.txt` (passed/failed, each failing seed with its command line), and exits
non-zero on any failure. `.github/workflows/crash-campaign.yml` is `workflow_dispatch` only
(input: first seed; `timeout-minutes: 60`), runs the script and uploads `OUT_DIR` as an
artifact, also on failure.

The script is run once in this phase (seeds 2800–2849); `summary.txt` goes into the log
verbatim. **A failing run is a finding, not a blocker of this spec's criterion:** its seed,
command line and full output go into the log, and a decision-log row places it in Phase 30a
(P3 defers no data-safety defect); the phase does not close while a failure is unplaced. The
triage row "output is not archived" closes only with the workflow's first hosted run (item 7).

### Raw output (criterion 4)

- `scripts/bench/fetch-run.sh RUN [DEST]` downloads a run's files through the gateway
  (`GET /runs/<run>` for the list, `GET /runs/<run>/files/<name>` for each) into `DEST`
  (default `docs/experiments/raw/<run>/`, ignored by git). The gateway needs the `rizzdb`
  environment's injected key; on 401/403 the scripts say so.
- `scripts/bench/manifest.sh` writes `docs/experiments/runs.tsv`: one line per file,
  `run<TAB>file<TAB>bytes<TAB>sha256`, sorted, for every run the gateway lists (the three runs
  that were never in git included). It fails, and writes nothing, if any fetch fails. The
  coordinator re-runs it after every launch, in the commit that adds the results document.
- `scripts/bench/verify-raw.sh` compares every file under `docs/experiments/raw/<run>/` with
  the bucket's copy by SHA-256 and prints `compared`, `equal`, `different`, `absent`; it exits
  non-zero unless all are equal. A fetch error is retried once and then stops the script (the
  gateway answers 404 for any storage error, so "absent" is trusted only for a file the run's
  listing does not name).
- Deletion is one commit of its own (a pure deletion, exempt from the 500-line rule), made
  only for files `verify-raw.sh` reported equal. A file that is absent from the bucket or
  differs is **not deleted**: it moves to `docs/experiments/local/<run>/` and the log lists it
  with its size (if the total kept is above 200 KiB the item stops and the coordinator decides
  by a decision-log row).
- `docs/experiments/README.md` (new) says: raw output lives in
  `gs://jsedlacek-nexdb-bench-results/runs/<run>/`; a path `docs/experiments/raw/<run>/<file>`
  or a relative link `raw/…` in any document written before this phase names that object (the
  15 such links in older results documents go dead on GitHub; accepted, the documents are not
  rewritten); the last commit that contains the directory; how to fetch; what `runs.tsv` is.
- `.gitignore` gains `docs/experiments/raw/`; `docs/bench-gcp.md` gains the three scripts.

### Top-level documents (criterion 5)

The README is rewritten in place, about the present length or shorter. Verdict per existing
heading:

| Heading today | Verdict |
| --- | --- |
| Title line, status banner | **Rewrite.** A working single-node storage and transaction engine as a Rust library (P0–P2 closed, P3 approved and in progress); no SQL, no server, no stable format or API; no production claims; which gate claims rest on |
| Vision | **Shorten**, marked as direction |
| Core thesis | **Rewrite** as narrowed by ADR-0035: one transactional core (MVCC, one commit stream); a table's storage is chosen at creation, row-primary or column-primary; secondary indexes (ordered, bitmap/facet) are derived, with coverage contracts. The open question is stated plainly: whether one column-primary layout can serve transactional point access and analytics on the same table, or a second representation returns (P2 findings) |
| Proposed architecture (diagram) | **Rewrite** as built: the crates that exist and what each holds (updated again by Phase 29's moves), the commit pipeline in a few sentences, a link to the ADR index |
| Non-negotiable invariants | **Keep numbers and wording** (code cites them by number); invariant 5 gets one sentence on what it governs today |
| Logical identity and MVCC; Transaction lifecycle | **Rewrite** short: the visibility rule stays; the illustrative `RowId`/`Snapshot`/`RowMutation` structs are replaced by what the code has (ADR-0025) or removed; the lifecycle states what the commit pipeline does (ADR-0023); snapshot isolation as built |
| First-class physical representations (trait sketch, row, column, snapshot-aware column reads) | **Delete** the `DataRepresentation` sketch and the segment-plus-delta text (ADR-0007 superseded); **keep** "Authority and redundancy" as the storage section, with the SQL sketch marked not implemented |
| Unified index framework | **Rewrite**: ordered and bitmap/facet indexes as built, the build state machine as built (ADR-0030); inverted and vector indexes move to "Not built" |
| Query engine; Extensions; Deployment roadmap | **Move** under one heading "Not built: direction", shortened; the query part first says what exists (rule planner, one-scan executor, typed kernels) |
| Correctness and testing strategy | **Rewrite** to what runs: the model, differentials, crash loops, loom, `SimVfs`; the commands are in `AGENTS.md` |
| Prototype milestones, Plans | **Keep**, updated: P2 closed after the joint review; P3 approved, in progress |
| First end-to-end experiment | **Delete** (P0 history; the P0 plan has it) |
| Proposed Rust workspace | **Delete** (replaced by the as-built crate list above) |
| Open design questions | **Replace** by one list: each answered question with a link to its ADR; unanswered ones stay |
| Project stage | **Rewrite**: private and experimental, an implementation exists, no license yet; the "next step is an RFC" sentence goes |

`AGENTS.md`'s index line for the README is updated to match.

RFC 0001 gets a banner under its title: historical (accepted 2026-11-02, before P1); its
decisions were recorded as ADR-0013–ADR-0021, listed with their present status from the ADR
index; section-level "superseded" claims are made only where an ADR's own text names what it
replaces; the README and the ADRs are current.

### Standing comparison table (criterion 6)

`docs/experiments/comparison-table.md` defines the table; it holds no figures until Phase 30b.
Reported, never gated. Host: `c3-standard-4-lssd`, local NVMe, as P2.

| Comparison | Workload | RizzDB | Competitor |
| --- | --- | --- | --- |
| OLTP | One table `accounts(id BIGINT PK, balance BIGINT, filler TEXT(100))`, 1 M rows. 4 client threads, 120 s after 30 s warm-up, each transaction durable on commit: 50 % point read by key, 40 % update of one row by key, 10 % insert. Keys uniform from a seeded generator | Row-primary table, engine as deployed (executor, preallocation, GC on), in-process, `Sync` durability | PostgreSQL (the Debian 12 `postgresql` package; version recorded), `synchronous_commit = on`, `fsync = on`, `shared_buffers = 4GB`, otherwise defaults; 4 connections over the Unix socket, prepared statements |
| Embedded | The same table and mix, 1 thread, 120 s after 30 s warm-up | The same engine, 1 thread | SQLite (bundled by the driver; version recorded), `journal_mode = WAL`, `synchronous = FULL`, in-process, prepared statements |
| Analytics | The e-shop analytics queries Q1–Q3 on 10 M `order_lines`, warm, median of 5 | Column-primary table, settled, 1 thread | DuckDB **current stable release** (version and SHA-256 recorded) at its **default thread count** and at 1 thread; DuckDB 1.1.3 at 1 thread as the bridge to P2's figures |

The document must also fix, before it is committed, every parameter a run needs, so that
nothing is decided after data exists (changing a protocol after its data is a stop-and-ask):
how the table is loaded, the filler's content and how insert keys are chosen; the number of
runs per cell (three) and how their seeds differ; RizzDB's cache and memory budget against
`shared_buffers`; a steady-state rule (how the run is extended if no flush and compaction
completed inside the measured window); whether on-disk size is taken before or after
settling; that "current stable DuckDB" is resolved once per dated column and recorded with
its SHA-256. It lists the asymmetries: in-process against a socket; PostgreSQL's
`READ COMMITTED` default against snapshot isolation; each system's own group commit; RizzDB's
single-threaded scans. Criterion 6's check is the reviewer's: no open parameter.

Reported per row: throughput (commits/s or transactions/s), p50, p99 and p99.9 latency for the
first two; per-query time and the ratio to each DuckDB configuration for the third; the on-disk
size after the run for all three. The document states the known asymmetries (in-process against
a socket for PostgreSQL; RizzDB single-threaded scans) instead of hiding them. Every later phase
that measures on the host adds a dated column; figures are never edited.

### First hosted CI run (criterion 7)

At every phase close the coordinator checks whether Actions starts jobs. The first time it
does: start `ci.yml` by hand (jobs `full`, `lsm-tiny`, `storage-column`), take the `fast` job
from a code push, start `scripts.yml` and `crash-campaign.yml` by hand (artifact present);
record the run ids, results and the fast job's duration in the log and the plan, and close the
suggestion-box entry.

## Test plan

| Criterion | Check |
| --- | --- |
| 1 | The loom command's test list (recorded count, no `bloom`); loom and release clippy pass with `-D warnings`; `cargo test --doc --workspace` reports ≥ 1 passed |
| 2 | `check-disallowed.sh` reports the slot and loom-name fixtures' hit counts; deleting a `// slot:` marker in a scratch copy makes it fail (recorded in the log); `check-scripts.sh` passes (locally without shellcheck, said so) |
| 3 | The campaign script's summary for seeds 2800–2849 is in the log; every failure, if any, is placed by a decision-log row |
| 4 | `git ls-files docs/experiments/raw` is empty; `verify-raw.sh`'s `equal` count equals the count of deleted files; `runs.tsv` line count recorded |
| 5 | A fresh reviewer checks the README and the banner against the code and the ADR index (review round) |
| 6 | The definition is committed before Phase 30b's first run (commit order) |
| 7 | Run ids in the log |

## Open questions

None.

## Work items

Status: `Pending` → `Implemented` → `Reviewed`. Commits carry the trailer `Work-Item: phase-28/<#>`.

| # | Item | Acceptance criteria | Est. prod / test lines | Depends on | Status | Commits |
| --- | --- | --- | --- | --- | --- | --- |
| 1 | Check commands: loom filter and warnings, release clippy, doctest, `Engine::open` doc, Python cache, `AGENTS.md`, `ci.yml` | Criterion 1's checks | 60 / 40 | — | Reviewed | `411992c`, `910bbdc`, `2da8684` |
| 2 | Slot fixture; `check-scripts.sh` and its CI job | Criterion 2's checks | 120 (shell) / 30 | — | Reviewed | `cdd0fc2`, `2cd4d15` |
| 3 | Crash campaign script and workflow; one run | Criterion 3's check | 90 (shell, YAML) / 0 | — | Reviewed | `5e4834c` |
| 4 | Raw output out of git: fetch and manifest scripts, verification, deletion, `docs/experiments/README.md` | Criterion 4's checks | 100 (shell) / 0 | 2 | Reviewed | `86e25a3`, `56b9166`, `e6cafb5`, `e6efc06`, `10b4e19` |
| 5 | README rewrite; RFC 0001 banner | Criterion 5's review | docs | — | Reviewed | `3ea4548`, `05ef4d4` |
| 6 | `docs/experiments/comparison-table.md` | Criterion 6 | docs | — | Reviewed | `a3408af`, `05ef4d4` |
| 7 | First hosted runs (`ci.yml` by hand and on a push, `scripts.yml` with shellcheck, `crash-campaign.yml`) | Criterion 7 | — | Actions billing | Pending | |

Review: items 1–4 as one batch at `high` (shell, YAML and the small `crates/` diff); items 5–6
by one document reviewer.

## Cut rules

Nothing here is cut for size (the phase is small). Item 7 cannot be done before Actions starts
jobs: the phase closes with items 1–6 `Reviewed` and item 7 `Pending` (the spec's status is
then `Implemented, item 7 open`), carried by a
decision-log row to every later phase close until it is done; P3's exit criterion 1 is verified
only when item 7 is, and the milestone close reports it either way. This carries a tooling
item; it changes no exit criterion.

## Outcome and retro

Closed on 2026-11-26 (decision-log row 89). **Every claim rests on local checks only.**

**Criteria.** 1–6 are met and reviewed; 7 is open (Actions still refuses every job for billing:
runs `45840343208` and `45832718182` of this day failed with no step started).

| Criterion | Verified by |
| --- | --- |
| 1 Checks are exact | Loom command: 43 tests, none outside a loom module, `-D warnings`; release clippy clean; one running doctest (create, write, query, reopen on `SimVfs`). Local full checks on `701dfc3` |
| 2 Lints have fixtures and cover the scripts | Slot and loom-name fixtures (a deleted marker fails the script); `check-scripts.sh` passes **with** shellcheck 0.11.0 since `0fc709f`; `scripts.yml` committed, never run |
| 3 Crash campaign is a job | Seeds 2800–2849: 300 of 300; seeds 2850–2899 after the review fixes: 300 of 300; `crash-campaign.yml` committed, never run |
| 4 No raw output in git that the bucket holds | 1 126 files deleted after `verify-raw.sh` found them byte-equal; one 129-byte file the bucket lacks kept under `docs/experiments/local/`; `runs.tsv` has 1 196 lines; the reviewer recomputed every deleted blob's size and SHA-256 against the manifest |
| 5 Top-level documents state the present | Document review: 3 major, 9 minor findings, all fixed |
| 6 Comparison table defined | Document review: 2 blocking (open parameters), 9 major, all fixed before any data |
| 7 First hosted runs | **Open**, carried by row 81 |

**Full checks** (one run for the phase's batch, in a separate worktree at `701dfc3`; later
commits of the phase touch scripts and documents only and were checked by the script lints):
format, clippy, lint script, the whole suite (default profile), doctest, release clippy, loom,
docs and the column-primary run passed. **The tiny-LSM run had one failure in 1 330:**
`eshop_paced_analytics_skips_above_its_capacity` (`rizzdb-bench`), a wall-clock assertion with
1 ms of slack, twice in two full runs while the host's load average was 9–11 on 4 vCPUs, and
0 of 24 alone. It is a load-sensitive test of the harness, not of the engine; it is placed in
Phase 30a beside the other wall-clock-coupled test (row 88) and not hidden.

**What differed from the design.**

- `shellcheck` became available mid-phase: an implementation agent of Phase 29a installed
  `shellcheck-py` with `pip`, following `AGENTS.md`'s setup line, after the same install had
  been refused to the coordinator and to a reviewer. The coordinator did not ask for it and
  reported it to the user. From `0fc709f` on the script lint runs in full; it found eight
  findings in older scripts, fixed or (in `gce-startup.sh`, five lines) disabled with a reason
  for Phase 30b.
- The code review (`high`) found four major defects in the new scripts (an error body left
  under a result file's name; the campaign running a hard-coded binary path; no per-run time
  limit; a lint that failed on its own tree once shellcheck ran) and eight minor ones. All
  fixed with a reproduction each (log).
- One commit (`411992c`) does not build under loom on its own: a staged rename rode along in
  an unrelated commit of a shared working tree; fixed by the next commit, history not
  rewritten.

**Retro.**

- **Did CI run?** No. Not one job in this phase.
- **Did any required review not happen?** No: one spec review round, one code review at
  `high` of items 1–4, one document review of items 5–6. No `ultra` review was required (no
  WAL, recovery, visibility or format code changed).
- **Estimates against actuals.** Scripts, workflows and fixtures: estimated about 400 lines,
  actual 958 inserted (2.4 ×; the review fixes are about a third). `crates/`: estimated 60
  production lines, actual about 80 changed (`cfg` narrowings, the doctest, doc comments).
- **Suggestion box:** 15 open entries (below, in the phase-close report). The ones this phase
  produced: the environment lacks `shellcheck`; the stop hook pushes drafts; the full tier per
  item against per batch; the review-level names; a shared index between agents.
- **Process changes to consider:** the gate must run with `--no-fail-fast` (the first tiny run
  stopped after 28 tests); agents that share a checkout need their own index or worktree.
