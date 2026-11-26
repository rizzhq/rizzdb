# Phase 28 — Process and tooling (remaining items)

- **Status:** Draft
- **Log:** `docs/specs/logs/phase-28-log.md`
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
   fires; the gateway and the startup script are linted by one script that CI runs.
3. **The crash campaign is a job.** One script runs the 300-run campaign; a hand-started
   workflow runs it and archives its output.
4. **No raw output in git.** `docs/experiments/raw/` is gone from the tree; every removed file is
   verified byte-equal to the bench bucket's copy first, and a manifest in the repository lists
   each run and file with its SHA-256.
5. **Top-level documents state the present.** The README's status, thesis, workspace and
   milestones match the code and ADR 0035; RFC 0001 carries a historical banner;
   `Engine::open`'s documentation matches what it refuses.
6. **The standing comparison table is defined** (workloads, configurations, what is reported),
   before any of its data exists.
7. **First hosted CI run** recorded with the fast job's duration. Blocked on Actions billing;
   see [Cut rules](#cut-rules).

## Scope

In: the seven criteria. Out: any engine behaviour change (the only `crates/` changes are
warning fixes, documentation and the doctest); implementing or running the comparison table
(Phase 30b builds the drivers and the close launch measures it); replacing the awk lints by
visibility (Phase 29, where boundaries move).

## Design

### Check commands (criterion 1)

- **Loom.** Today `--lib loom` is a substring filter and also runs `bloom` tests. Every loom
  test lives in a module named `loom_tests`, `loom_flag`, `loom_read_guard` or `loom` (in
  `lsm::publish`). The new command passes two filters, `loom_` and `::loom::`, which no
  non-loom test path contains (checked by the item: the list of selected tests under
  `--cfg loom` contains no test outside those modules, and the count is recorded in the log).
  `RUSTFLAGS="--cfg loom -D warnings"`; the warnings (dead code that only non-loom builds use)
  are fixed with `#[cfg(not(loom))]` on the item or, where the item is test-only, by the
  narrowest `cfg`; no blanket `allow`.
- **Release warnings.** The full tier gains
  `cargo clippy --workspace --all-targets --release -- -D warnings`. Warnings it shows today
  are fixed the same way (items used only under `debug_assertions` get that `cfg`).
- **Doctest.** `nexdb-query`'s crate example (` ```ignore `) becomes a compiling, running
  example on a temporary directory: create an engine, create a table, commit rows, run one
  query, drop the engine, reopen, query again. If the crate cannot name a temporary directory
  without a new dependency, the example uses `std::env::temp_dir()` with a process-unique
  subdirectory and removes it at the end.
- **`Engine::open` documentation** states exactly the refusals the function implements (the
  reviewer's finding: the doc promises a broader LSM refusal). The item reads the function and
  rewrites the doc comment; if the *code* is what is wrong, that is a defect for Phase 30a and
  is logged there, not fixed here.
- **Committed Python cache** (`scripts/bench/gateway/__pycache__/`) is removed and
  `__pycache__/` is ignored.
- `AGENTS.md` and `.github/workflows/ci.yml` carry the new commands in the same commit.

### Lints (criterion 2)

- **Slot-rule fixture.** `tests/fixtures/slot/reads.rs` with marked `// VIOLATION:` lines and
  the allowed forms (a `// slot:` marker on the line and on the line before, a test module).
  The awk program becomes a shell function, as the probe and dispatch checks are, and the
  script fails unless it reports exactly the marked lines.
- **Script lint.** `scripts/check-scripts.sh`: `bash -n` and `shellcheck` on
  `scripts/**/*.sh`, `ruff check` and `python3 -m py_compile` (to a temporary directory) on
  `scripts/bench/gateway/`. A missing tool is an error that names the install command
  (`pip install ruff shellcheck-py`), never a silent skip. Findings in today's scripts that are
  style only are fixed; findings that are the behavioural defects triaged to Phase 30b (token
  in arguments, swallowed failures, timeouts, shared session) are **not** fixed here: the line
  gets a `# shellcheck disable=…`/`# noqa: …` with `Phase 30b` in the comment, and the log
  lists each.
- CI: a `scripts` job on pushes that change `scripts/**`, running `check-scripts.sh`. The
  per-push list in `AGENTS.md` gains the script (it takes seconds).

### Crash campaign (criterion 3)

`scripts/crash-campaign.sh [FIRST_SEED] [OUT_DIR]` runs the matrix of Phase 26 note 63:
`release-checked`, 50 seeds from `FIRST_SEED` × {reference, LSM, column-primary} × {0 %, 50 %
`Async`}, `--rows 300 --iterations 2`, backup stream on. It writes one output file per run and
a `summary.txt` (passed/failed, the failing seeds and their command lines), exits non-zero on
any failure, and takes its exact subcommand flags from the bench binary as it is today.
`.github/workflows/crash-campaign.yml` is `workflow_dispatch` only (input: first seed), runs
the script and uploads `OUT_DIR` as an artifact, also on failure. Locally the output directory
is the archive; the log records where a run's summary went. The script is run once in this
phase (seeds 2800–2849) and its summary is recorded in the log.

### Raw output (criterion 4)

- `scripts/bench/fetch-run.sh RUN [DEST]` downloads a run's files through the gateway
  (`GET /runs/<run>` for the list, `GET /runs/<run>/files/<name>` for each).
- `scripts/bench/manifest.sh` writes `docs/experiments/runs.tsv`: one line per file,
  `run<TAB>file<TAB>bytes<TAB>sha256`, sorted, for every run the gateway lists.
- Before deletion, every file under `docs/experiments/raw/<run>/` is compared with the bucket's
  copy by SHA-256. A file that is absent from the bucket or differs is **not deleted**: it
  moves to `docs/experiments/local/<run>/` and the log lists it with its size (expected: none
  or a few locally produced files; if the total kept is above 200 KiB the item stops and the
  coordinator decides by a decision-log row).
- `docs/experiments/README.md` (new) says: raw output lives in
  `gs://jsedlacek-nexdb-bench-results/runs/<run>/`; a path `docs/experiments/raw/<run>/<file>`
  in any document written before this phase names that object; how to fetch; what `runs.tsv`
  is. Older documents, specs and reviews are not rewritten.
- `.gitignore` gains `docs/experiments/raw/` so a fetched copy cannot be committed.
- The process rule ("raw output stays in the bucket") already exists; `docs/bench-gcp.md`
  gains the two scripts.

### Top-level documents (criterion 5)

The README is rewritten in place to these contents, about the present length or shorter:

- **Status:** a working single-node storage and transaction engine as a Rust library (P0–P2
  closed, P3 consolidation in progress); no SQL, no server, no stable format or API; local
  checks and the measurement host are named; no production claims.
- **Thesis as narrowed by ADR 0035:** one transactional core (MVCC, one commit stream); a
  table's storage is chosen at creation, row-primary or column-primary; secondary indexes
  (ordered, bitmap/facet) are derived, with coverage contracts. The open question is stated
  plainly: whether one column-primary layout can serve transactional point access and
  analytics on the same table, or a second representation returns (P2 findings, the point-read
  misses).
- **Architecture as built:** the crates that exist and what each holds (the tree is updated
  again by Phase 29's moves), the commit pipeline in three sentences, links to the ADR index.
- **Invariants 1–7 keep their numbers and wording** (code comments cite them by number);
  invariant 5 gets one sentence on what it governs today. `RowId` and the illustrative types
  are replaced by what the code has or removed.
- **Vision and roadmap** (JSON, full-text, vector, extensions, distributed) move under one
  heading "Not built", shortened, marked as direction and not plan; the milestone list M1–M8
  and the plan links stay, updated (P3 approved and in progress).
- **Removed:** "Proposed Rust workspace", "Open design questions" that ADRs have answered
  (each answered question is replaced by a link to its ADR in one list), "Project stage"'s
  claim that no implementation exists and the "next step is an RFC" sentence.

RFC 0001 gets a banner under its title: historical (written 2026-11-02 before P1), which of its
sections are superseded and by which ADRs (taken from the ADR index, not from memory), and that
the README and the ADRs are current.

### Standing comparison table (criterion 6)

`docs/experiments/comparison-table.md` defines the table; it holds no figures until Phase 30b.
Reported, never gated. Host: `c3-standard-4-lssd`, local NVMe, as P2.

| Comparison | Workload | NexDB | Competitor |
| --- | --- | --- | --- |
| OLTP | One table `accounts(id BIGINT PK, balance BIGINT, filler TEXT(100))`, 1 M rows. 4 client threads, 120 s after 30 s warm-up, each transaction durable on commit: 50 % point read by key, 40 % update of one row by key, 10 % insert. Keys uniform from a seeded generator | Row-primary table, engine as deployed (executor, preallocation, GC on), in-process, `Sync` durability | PostgreSQL (the Debian 12 `postgresql` package; version recorded), `synchronous_commit = on`, `fsync = on`, `shared_buffers = 4GB`, otherwise defaults; 4 connections over the Unix socket, prepared statements |
| Embedded | The same table and mix, 1 thread, 120 s after 30 s warm-up | The same engine, 1 thread | SQLite (bundled by the driver; version recorded), `journal_mode = WAL`, `synchronous = FULL`, in-process, prepared statements |
| Analytics | The e-shop analytics queries Q1–Q3 on 10 M `order_lines`, warm, median of 5 | Column-primary table, settled, 1 thread | DuckDB **current stable release** (version and SHA-256 recorded) at its **default thread count** and at 1 thread; DuckDB 1.1.3 at 1 thread as the bridge to P2's figures |

Reported per row: throughput (commits/s or transactions/s), p50, p99 and p99.9 latency for the
first two; per-query time and the ratio to each DuckDB configuration for the third; the on-disk
size after the run for all three. The document states the known asymmetries (in-process against
a socket for PostgreSQL; NexDB single-threaded scans) instead of hiding them. Every later phase
that measures on the host adds a dated column; figures are never edited.

### First hosted CI run (criterion 7)

At every phase close the coordinator checks whether Actions starts jobs. The first time it
does: start `ci.yml` by hand, record the run id, the four jobs' results and the fast job's
duration (from a push run) in the log and the plan, and close the suggestion-box entry.

## Test plan

| Criterion | Check |
| --- | --- |
| 1 | The loom command's test list (recorded count, no `bloom`); loom and release clippy pass with `-D warnings`; `cargo test --doc --workspace` reports ≥ 1 passed |
| 2 | `check-disallowed.sh` reports the slot fixture's hit count; deleting a `// slot:` marker in a scratch copy makes it fail (recorded in the log); `check-scripts.sh` passes |
| 3 | The campaign script's summary for seeds 2800–2849: 300 of 300 |
| 4 | `git ls-files docs/experiments/raw` is empty; the verification's count of compared files equals the count of deleted files; `runs.tsv` line count recorded |
| 5 | A fresh reviewer checks the README and the banner against the code and the ADR index (review round) |
| 6 | The definition is committed before Phase 30b's first run (commit order) |
| 7 | Run id in the log |

## Open questions

None.

## Work items

Status: `Pending` → `Implemented` → `Reviewed`. Commits carry the trailer `Work-Item: phase-28/<#>`.

| # | Item | Acceptance criteria | Est. prod / test lines | Depends on | Status | Commits |
| --- | --- | --- | --- | --- | --- | --- |
| 1 | Check commands: loom filter and warnings, release clippy, doctest, `Engine::open` doc, Python cache, `AGENTS.md`, `ci.yml` | Criterion 1's checks | 60 / 40 | — | Pending | |
| 2 | Slot fixture; `check-scripts.sh` and its CI job | Criterion 2's checks | 120 (shell) / 30 | — | Pending | |
| 3 | Crash campaign script and workflow; one run | Criterion 3's check | 90 (shell, YAML) / 0 | — | Pending | |
| 4 | Raw output out of git: fetch and manifest scripts, verification, deletion, `docs/experiments/README.md` | Criterion 4's checks | 100 (shell) / 0 | 2 | Pending | |
| 5 | README rewrite; RFC 0001 banner | Criterion 5's review | docs | — | Pending | |
| 6 | `docs/experiments/comparison-table.md` | Criterion 6 | docs | — | Pending | |
| 7 | First hosted CI run | Criterion 7 | — | Actions billing | Pending | |

Review: items 1–4 as one batch at `high` (shell, YAML and the small `crates/` diff); items 5–6
by one document reviewer.

## Cut rules

Nothing here is cut for size (the phase is small). Item 7 cannot be done before Actions starts
jobs: the phase closes with items 1–6 `Reviewed` and item 7 `Pending`, carried by a
decision-log row to every later phase close until it is done; P3's exit criterion 1 is verified
only when item 7 is, and the milestone close reports it either way. This carries a tooling
item; it changes no exit criterion.

## Outcome and retro

Filled in at phase close.
