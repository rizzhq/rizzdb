# Phase 30a — Review defects

- **Status:** Approved (2026-11-27, by the coordinator under delegation, decision-log row 107; two review rounds, log)
- **Log:** `docs/archive/phases/logs/phase-30a-log.md`
- **Plan section:** [P3 plan, Phase 30a](../p3-plan.md#phase-30a--review-defects)
- **ADRs:** none new. Item 2's `create` rule and item 5's backup cleanup rule are dated
  amendments of the ADRs that describe them (0038, 0040) where their text changes, in the
  fixing commit.
- **References:** none studied; the phase fixes found defects and designs no mechanism.
- **Depends on:** Phase 29b closed. Started before Phase 29c (decision-log row 106): items
  marked "after 29c" touch code 29c moves and wait for its close.
- **Gate for every claim:** local checks only, until GitHub Actions starts jobs (row 81).

## Goal and exit criteria

Close the review findings the [triage](../review-triage.md) places in Phase 30a. P3's
criterion 5: **each defect has a test that fails without the fix.**

1. **Every 30a row of the triage is closed** by one of: a fix with a test that failed before
   it (the log names the test and quotes its failure on the parent commit); a finding shown
   not to be a defect, with the code that shows it and a test or assertion that pins the
   reason; a test-only fix for a test that was wrong.
2. **The `ultra` review of `0766432` has run**, its findings are in the log, and each
   blocking or major finding is fixed under criterion 1.
3. **No load-sensitive test is fixed by a longer timeout.** Each of the four named tests
   passes 200 of 200 runs under synthetic load (row 88's rule: `stress-ng --cpu` at twice
   the core count, or the equivalent loop the log names).
4. **The differentials run in `release`** by one named command, in `AGENTS.md`'s full checks
   and the CI matrix; Phase 29c's gates use the same command.
5. **No behaviour changes beyond the items below.** Each item's public-behaviour change is
   listed in "Contract changes"; anything else found while fixing is reported, not fixed.

## Scope

In: `open`'s removal of foreign `*.tmp` and `wal-spare-*` files (item 25, added by decision
row 109 after the batch A review; first listed here as out of scope), the 22 triage rows placed in 30a (lines 20–36 without 34, 120–125), the `0766432`
review and its findings, and one engine defect found while locating row 122 (item 17).

Out:

- Performance work, including lifting the planner's `Float64` exclusions (P4 rewrites the
  planner).
- Private fields for `DataType::Decimal` (30 pattern sites and a lint's premise; P4's facade).
- The maintenance driver and the benchmark harness (30b).

## Design

Each item: the defect, the failing test, the fix. Paths are as of `03e8871`.

### Data safety

**Item 2 — `create` deletes foreign files** (`rizzdb-log` `checkpoint.rs` `bootstrap`).
Everything `holds_data` does not recognise is removed as a leftover.
*Test:* a directory with `notes.txt`; `bootstrap` (and `Engine::create`) must fail and the
file must remain, byte for byte. A second case: each leftover shape an interrupted `create`
can leave is still cleaned up (the existing `bootstrap_removes_leftovers_but_not_data` plus
one case per shape).
*Fix:* an allow-list of names `create` itself can leave: the lock file, a `.sys` file with
id ≤ 1, a manifest name, `checkpoint_name(0)`, a segment name without data, a spare, and
the temporary name of each where the writer uses one (the implementer lists the writers'
names from the code; each has a test case). Any
other name: `Error::DirectoryNotEmpty { name }` (new variant in `rizzdb-core`), returned
before anything is removed.

**Item 3 — no parent-directory fsync** (`StdVfs::new`). A created database directory can
vanish after a crash.
*Test:* `SimVfs` has no parent, and a real file system does not show an fsync. The creation
becomes `create_dir_durable(path, sync: &dyn Fn(&Path) -> io::Result<()>)`; the test passes
a recording closure and expects one sync per created directory's parent, deepest first, and
none when the directory exists.
*Fix:* `StdVfs::new` calls it with `File::open(parent)?.sync_all()`. A sync error fails
`new`. `backup.rs`'s comment and `Engine::create`'s doc say the engine does it.

**Item 4 — torn-tail safety rests on a caller convention** (`rizzdb-log` `recovery.rs`
`finish`). After a torn tail the caller must persist a manifest that covers the replay
before `finish` creates the next segment; only the truncation case checks it.
Both callers already persist whenever `torn_tail` is set, also with nothing replayed
(`needed` in the engine's recovery), and `covered` is the condition the truncation case
uses. *Verify first:* that no caller's write can be a no-op there (a lagging component);
if one can, the item stops for the coordinator.
*Test:* a `torn_tail` fixture driven through `plan` → `replay` → `finish` without the
write: `finish` must return `Unsupported`; today it returns `Ok` and the next open fails
with `WalCorrupted`.
*Fix:* the `covered` check applies when `report.torn_tail` is set, before the segment is
created. A hard error, as for truncation.

**Item 5 — failed backup cleanup can leave a manifest without its files** (`backup.rs`).
Both barrier errors are discarded and the payload is removed anyway.
*Test:* a wrapper `Vfs` over `SimVfs` (as `FailRemove` in `tests/lsm.rs`) that fails the
manifest's `remove`; and a second that fails the `sync_dir` after it, followed by
`crash(seed)` over 200 seeds. In both, a destination that still holds a manifest must
open.
*Fix:* if removing the manifest or the following `sync_dir` fails, cleanup stops and removes
nothing else. The doc comment says a failed backup may then leave a complete backup behind.

### Wrong results and panics

**Item 6 — a retained `Plan` reads the wrong column after drop and re-add**
(`rizzdb-query` `exec.rs` `run_counted`).
*Test:* the review's reproduction in `tests/query.rs`: plan, drop `payload`, add `payload`
with a default, run the old plan in a new transaction. Today: `[[Null]]`.
*Fix:* `run_counted` compares the reader's `TableDef` with `plan.def` and returns the
existing `Error::SchemaChanged { table }` on any difference. One `TableDef` comparison per
run; a rename also invalidates a plan.

**Item 7 — `Decimal` precision above 18 panics** (`rizzdb-core` `types.rs`). Engine paths
validate; public pure functions index `POW10` out of bounds.
*Test:* `DataType::Decimal { precision: 19, scale: 0 }` through `admits`, `i64_range`,
`Key::encode_typed`: no panic.
*Fix:* `max_units` is total; `admits` is `false` and `i64_range` is `None` for an invalid
type; `encode_typed` returns its existing type error.

**Item 8 — `IndexDef::bitmap_positions` panics on an ordered index** (`schema.rs`).
*Test:* an ordered `IndexDef`: `bitmap_positions()` is `&[]`; `rizzdb_query::BitmapCond`
built over it fails planning with an error, not a panic.
*Fix:* `&[]`, as `ordered_columns` does for a bitmap index. `bitmap_column` returns
`Option<&BitmapColumn>`; its guarded callers `expect` with the guard's reason.

### Bounds and races

**Item 9 — the conflict table grows without bound under unique indexes** (`conflict.rs`).
The prune budget is `2 × writes`; `record` also adds one entry per taken and per freed
unique tuple.
*Test:* `bulk_load_keeps_conflict_table_bounded` with one unique ordered index: the table's
length must stay under the existing bound over 10 commits.
*Fix:* `ConflictTable` counts entries it owes (`record` adds what it pushed; `prune` spends
`max(batch, owed)` and subtracts what it removed). The order prune-then-liveness inside the
commit section is unchanged; the loom model of the table runs unchanged.

**Item 10 — `SpareMaker::make` underflow** (`wal.rs`). Two callers that both read
`spare_skip == 1` wrap it to `u64::MAX`, which stops preallocation for good.
*Test:* the decrement becomes `take_skip(&AtomicU64) -> bool`; a unit test for 0 and 1, and
a two-thread test behind a `Barrier`, 10 000 rounds, asserting the counter never exceeds
its start.
*Fix:* `fetch_update` with `checked_sub`.

**Item 11 — `checkpoint_step` can move `checkpoint_wal_mark` backwards** (`storage.rs`).
The task loads the mark outside the `checkpoint_run` mutex and restores it after a failed
run, undoing an explicit checkpoint that ran in between. Liveness only: one spurious
checkpoint.
*Test:* a `testing` probe between the load and the run (the existing `capture_probe`
pattern); the probe runs a successful `checkpoint()`, the task's own run then fails; after
the backoff no checkpoint may run while the WAL appended since is below the threshold.
*Fix:* `checkpoint_step` takes `checkpoint_run` first and loads, runs and restores under
it (`checkpoint_holding_run`). Same rank as `checkpoint()`, after the close gate as today.

**Item 12 — one large commit bypasses the attach work bound** (`handover.rs` `try_attach`;
**after 29c**, where it moves to `rizzdb-index`). With N or fewer records queued, the
mutation cap `4 × N` is never checked, and no counter records the work.
*Test:* `work_batch: 3`; `before_attach` commits one record of 13 mutations. Today: attached
under the section, no counter shows 13. Expected: not applied under the section.
*Fix:* the mutation cap is checked on every attempt: over the cap, a non-final attempt
returns `Retry` (catch-up outside the section), the final one `Overflow` (the existing
restart with backoff). `SyncStats` records the mutations of ordinary attaches
(`max_attach_mutations`). Sustained commits above `4 × N` keep an index from attaching; that
is the existing overflow behaviour and is bounded by the backoff, not a new livelock.

**Item 17 — `wait_for_index` panics after an attach overflow** (`maintenance.rs`
`backing_off`; found while locating row 122). `restart_after_overflow` sets `retry_at`
without counting a rebuild; `backing_off` needs `rebuilds() > 0`; `wait_until_covered` then
sees three idle steps and asserts.
*Test:* force an overflow (`work_batch: 3`), then `wait_for_index` without an executor on a
`SimClock`: it must wait for the backoff and cover, not panic.
*Fix:* `backing_off` is true whenever a registered index's `retry_at` is in the future.

### Oracles and checks

**Item 13 — the model's `insert_as` skips the unique check** (`tests/model`).
*Test:* a unique ordered index, `insert` then `insert_as` with the same tuple:
`UniqueViolation`. *Fix:* the missing `unique_check` call.

**Item 14 — differentials in `release`.** The column scan's cross-checks (`check_skipped`,
the oracle's `check_excluded`, the shape assertions) and the commit's conflict cross-check
are debug-only, so a release build is compared against the oracles by no run.
*Fix:* a nextest profile `differentials` in `.config/nextest.toml` selecting the tests
listed in the log (the `colscan` unit differentials, `column_scan`, `column_tables`,
`differential`, `index_differential`, `facet_cross_check`, the query differential, the
model differentials); the full-check line
`cargo nextest run --workspace --release --profile differentials` in `AGENTS.md` and the
CI matrix. *Evidence that it can fail:* one mutation of the scan that only the release run
would otherwise miss is shown to fail the command (the log names it).

**Item 15 — ordered-index reads never recheck the tuple** (`ordered.rs` `index_rows`).
*Test:* a `TestHooks` flag that skips the tombstone of an updated row's old entry; an
update moves the row out of a range; the range read must panic with "engine bug" in a
debug build. *Fix:* in debug builds `index_rows` recomputes each committed row's entry and
asserts it equals the entry read. No release cost.

**Item 16 — float equality across layers** (`plan.rs` comments). The comments say `Value`
equality differs from SQL equality for `Float64`; `F64::new` normalises `-0.0` and NaN, so
it does not.
*Tests (`check_all_paths`):* `f = -0.0` finds a stored `0.0`; `f = NaN` finds NaN;
`f > +inf` returns the NaN rows; NULL is excluded; over the row path, an ordered index on
`Float64`, the column scan and the model. *Fix:* the three comments state the real reasons
for the exclusions. No code change; if a case disagrees across paths, it is a new defect
and the item stops for the coordinator.

**Item 18 — `FaultyTable` forwards no ordered-index method** (`testing.rs`). Confirmed: its
`ApplySink` and `TableReader` impls take the trait defaults, so an ordered index on a
faulted table is refused with `Unsupported`. No existing test is weakened (none creates
one); read-fault coverage of ordered reads is missing.
*Test:* in `read_errors.rs`, an ordered index on the faulted table; with faults on,
`index_range` and the unique probe return the injected error. *Fix:* the seven `ApplySink`
methods and two `TableReader` methods forward, with `check_read()` before the two reads.

**Item 19 — the column scan's source order on a tie.** Not a defect: no published root
holds two entries with one key, sequence and timestamp. A flush removes the frozen memtable
and adds its run in one root swap (`swap_version_with`); a compaction's inputs and outputs
never share a version; replay starts above the installed `freeze_ts`.
*Pin:* a `debug_assert` in `merge`/`consume` that no second source offers the timestamp
already chosen, exercised by `scan_equals_merge_all` in all three configurations; a test
that builds such an input by hand through `ColumnScanInput::new` and expects the assertion.
*Docs:* `ColumnScanInput` and the 29b spec's cut C2 say the order is free and why.

### Planner

**Item 20 — two-sided range pushdown drops the second bound** (`plan.rs` `pushdown_of`).
Slow, not wrong: the whole filter stays residual.
*Test:* `value > 1.0 AND value < 5.0`: the plan's `pushdown` has both bounds (and the
explain golden shows them); the scan skips groups wholly above the upper bound
(`capture_scan_stats`). *Fix:* every usable conjunct on the chosen column folds into one
`ValueRange` (the tighter bound wins, `Excluded` at equal values). A contradictory pair
keeps today's behaviour (the first conjunct only): an empty range has no representation and
P4 rewrites the planner.

### Tests that depend on time or load

**Item 21 — `a_failing_help_flush_is_retried_only_after_its_backoff`.** The test advances
the `SimClock` when the `Vfs` has failed, before the committer has computed `retry_at`.
*Fix (test only):* wait on `lsm_stats().help_failures`, which is counted after `retry_at`
is set.

**Item 22 — `filtered_counts_over_an_index_built_online`.** Probable cause: item 17. After
item 17, the 200-run rule decides; if it still fails, the log records the failure message
and the item continues from it.

**Item 23 — `eshop_paced_analytics_skips_above_its_capacity`.** The assertion
`latency ≤ service + 1 ms` measures the host's wake-up latency.
*Fix:* the slot arithmetic (due, next, skipped) becomes a pure function with a unit test on
synthetic durations; the integration test asserts what does not depend on wake-up (skips
occurred; the slot count matches elapsed time within 5 %).

**Item 24 — `workload_matches_the_shadow_oracle`.** Rebuilds are requested every second of
wall time; under load the index never stays attached long enough to answer ten reads.
*Fix:* the workload's triggers count events (a rebuild only after the index answered k
reads since the last one; a checkpoint every N commits). The time-based triggers stay for
the measured runs; the test uses the counted ones.

### Contract changes

| Item | Change visible to a caller |
| --- | --- |
| 2 | `create` on a directory with a foreign file fails with `DirectoryNotEmpty` instead of deleting it |
| 3 | `StdVfs::new` can fail on a parent-directory sync |
| 4 | `finish` refuses a torn-tail recovery whose manifest does not cover the replay |
| 5 | A failed backup can leave its files behind when the manifest could not be removed durably |
| 6 | `run` of a plan made before a schema change returns `SchemaChanged` |
| 7, 8 | Three public functions stop panicking; `bitmap_column` returns an `Option` |
| 25 | `open` leaves a `*.tmp` or `wal-spare-*` file alone unless its name is exactly one the engine writes |
| 12 | A commit above `4 × N` mutations delays an index attach to outside the commit section |

### Concurrency

Items 9, 11, 12 and 17 touch the commit section, a maintenance lock or the handover. None
adds a lock class or changes an order: item 11 takes an existing lock earlier on the task
path, at the rank `checkpoint()` already takes it. The loom command runs unchanged (43
tests) after each of them.

## Test plan

| Criterion | Check |
| --- | --- |
| 1 | Per item, the named test fails on the parent commit (failure quoted in the log) and passes after; for item 19 the assertion fires on the hand-built input |
| 2 | The review's report in the log; its findings as items under 1 |
| 3 | 200 of 200 under load for items 21–24, command and host load in the log |
| 4 | The `release` command passes; the mutation that it alone catches |
| 5 | Code review of each batch against "Contract changes"; the suite, tiny, column, loom and a crash campaign at each batch gate |

## Open questions

None.

## Work items

Status: `Pending` → `Implemented` → `Reviewed`. Trailer `Work-Item: phase-30a/<#>`. A fix
commit holds its test; the log shows the test failing on the parent.

| # | Item | Triage line | Est. prod / test | Depends on | Status | Commits |
| --- | --- | --- | --- | --- | --- | --- |
| 1 | `ultra` review of `0766432` (done: no defect; log). Its test-adequacy findings: the reviewer's three tests (fused check abandoned after a gap; a G7 and a G12 violation at a dropped value; structural chunks at all widths) join `encoding/tests.rs`, each shown to kill its mutant (M13, M16, M21); a colscan case for a slice after a tombstone on the select path; the three `proptest!` blocks take `rizzdb_seed::proptest_config()`; the docs name `select_i64` and the real condition of the select path; one of the two equivalent guards goes | 34 | 2 / 150 | — | Reviewed | `ce5bc28` |
| 2 | `create` and foreign files | 20 | 20 / 40 | — | Reviewed | `c268f22` |
| 3 | Parent-directory fsync | 29 | 15 / 25 | — | Reviewed | `03d7648`, `86e5e70`, `9dbc373`, `8610575` |
| 4 | Torn tail checked in `finish` | 30 | 5 / 30 | — | Reviewed | `fc3a26a` |
| 5 | Backup cleanup barrier | 22 | 8 / 100 | — | Reviewed | `b145cf2` |
| 6 | Stale `Plan` | 21 | 6 / 30 | — | Reviewed | `853f29f` |
| 7 | `Decimal` precision | 27 | 5 / 10 | — | Reviewed | `51e81c4` |
| 8 | `bitmap_positions` | 28 | 10 / 10 | — | Reviewed | `17cfd08` |
| 9 | Conflict-table budget (amended by row 110) | 24 | 10 / 30 | — | Reviewed | `62ca9c6`, `0579f63` |
| 10 | `SpareMaker` underflow | 25 | 5 / 25 | — | Reviewed | `5376a22`, `f474b81` |
| 11 | `checkpoint_wal_mark` | 26 | 15 / 40 | — | Reviewed | `dd1b570`, `c304501` |
| 12 | Attach mutation cap | 23 | 15 / 40 | 29c closed | Implemented; read by the coordinator; its independent review is part of Phase 30b's one review (row 128) | `1ace3f6`, `59db263` |
| 13 | Model `insert_as` | 31 | 1 / 15 | — | Reviewed | `5d0480a` |
| 14 | Differentials in `release` | 32 | 0 / 30 (config) | — | Reviewed | `5eba859`, `1609352` |
| 15 | Ordered-read recheck | 33 | 25 / 30 | — | Reviewed | `2f3f082`, `d360a0f` |
| 16 | Float equality cases | 35 | 0 / 40 | — | Reviewed | `3df3f45` |
| 17 | `backing_off` after overflow | (new, row 122's cause) | 3 / 40 | — | Reviewed | `a210ca6`, `3f81530` |
| 18 | `FaultyTable` forwarding | 124 | 35 / 40 | — | Reviewed | `66bb2f5`, `c236459`, `c718bc5` |
| 19 | Scan source order pinned | 125 | 2 / 20 | — | Reviewed | `867af74`, `6a16fd4` |
| 20 | Two-sided pushdown | 36 | 20 / 25 | — | Reviewed | `03d9a29` |
| 21 | Help-flush test | 123 | 0 / 4 | — | Reviewed | `d346d09` |
| 22 | Online-index facet test | 122 | 0 / 0 | 17 | Reviewed | `c1413dd`, `b5d40e7` |
| 23 | Paced-analytics test | 121 | 15 / 30 | — | Reviewed (the skipped-slot count by scheduled time, row 111; 200 of 200 under load in debug and in release) | `07c0fa8`, `cca37b1`, `a4a5a2d` |
| 24 | Shadow-oracle workload test | 120 | 25 / 5 | — | Reviewed | `67d7457`, `3e95f6d` |
| 25 | `open` removes only the engine's own leftovers: a `*.tmp` or `wal-spare-*` name that is not exactly a name the engine writes is left alone (batch A review finding 10, row 109) | — | 15 / 30 | 2 | Reviewed | `241666d`, `3bba67d` |
| 26 | A failed explicit `checkpoint()` restores `checkpoint_wal_mark` (batch C review finding 6, row 110) | — | 5 / 30 | 11 | Reviewed | `5f9a417` |

Expected net: about +240 production lines, +660 test lines.

Review batches, each by a fresh agent that does not see the author's reasoning: items 1–5
at `ultra` (item 1's tests; deletion, durability, recovery); items 6–8, 13, 16, 20 at `high`; items 9–11,
15, 17–19 at `ultra` (the commit section, a lock taken earlier, visibility of rows); item 12
at `ultra` after 29c; items 14, 21–24 at `high`. Each batch's done gate is one run of the
full checks, with `--no-fail-fast`, and a crash campaign.

## Cut rules

No item is cut by the coordinator: deferring a data-safety, liveness or resource-bound
defect out of P3 is the user's decision. Items 16 and 20 (a comment and a slow plan) may
move to P4 by a decision-log row if the phase runs over. If a fix needs a behaviour change
this spec does not list, the item stops and the coordinator amends "Contract changes" (a
logged contract change) or asks the user.

### Amendment (2026-11-27, decision row 110)

Item 9's budget is `max(batch, 2 × the entries this commit records)`, not `max(batch, owed)`:
the batch C review measured the latter pruning a whole backlog under the commit mutex (539 ms
for a one-row commit after 1 000 000 rows, release). Twice what the commit records keeps the
table bounded in steady state, drains a backlog geometrically and keeps a commit's prune
proportional to its own size. `owed` stays as the table's count.

## Outcome and retro

**Closed on 2026-11-29** (prototype mode, row 128): item 12 is implemented (`1ace3f6`, `59db263`; the ci profile 1 370 of 1 370, loom 43), so criterion 1 is met; the full checks run once more at the close of Phase 30b. The earlier text below is of 2026-11-28.

Items 1–11 and 13–26 closed on 2026-11-28 (decision-log row 112). **Item 12 is open and the
phase with it:** it depends on Phase 29c, which waits for the user. **Every claim rests on
local checks only** (GitHub Actions still refuses jobs for billing).

| Criterion | Verdict | Verified by |
| --- | --- | --- |
| 1 Every 30a row of the triage is closed | **Met except triage line 23 (item 12)** | The log names each item's test and quotes its failure on the parent commit; four independent reviews (batches A and C at `ultra`, B and D at `high`) reverted every fix against its test |
| 2 The `ultra` review of `0766432` has run | Met | Item 1: no defect; its three test-adequacy findings are tests in `encoding/tests.rs` |
| 3 No load-sensitive test fixed by a longer timeout; 200 of 200 under load | Met | Items 21–24, each 200 of 200 under 8 busy loops on 4 cores, in debug and in release (log); item 23 only after its skipped-slot count went by scheduled time (row 111) |
| 4 The differentials run in `release` by one command | Met locally; **the CI job has never run** | `cargo nextest run --workspace --release --profile differentials` (114 tests) in `AGENTS.md` and `ci.yml`; in the gate below |
| 5 No behaviour change beyond the items | Met | "Contract changes" plus the amendment of item 9; items 25 and 26 were added by rows 109 and 110 |

**Full checks on `c922947`** (one run in a separate worktree, `--no-fail-fast`): format, both
clippy runs, the lint script, the whole suite (1 390 of 1 390), doctest, the release
differentials (114 of 114), release clippy, loom (43), both documentation builds,
`check-bench-plain.sh`, the tiny-LSM run (1 390 of 1 390), the column-primary run (1 390 of
1 390), the four single-crate checks, the script lint (shellcheck run) and a crash campaign
(seeds 3500–3549, 300 of 300) passed.

**Reviews.** 95 reverts and mutants across the four batches; every non-equivalent survivor
has a test now, except `index_backfilled` removed alone (accepted, row 111). No blocking
finding; three major ones, all fixed: a retry after a failed directory sync synced nothing
(A1), item 9's budget (C1), item 15's panic where the contract is `SnapshotTooOld` (C3).

**What differed from the design.**

- **Two of the spec's own designs were wrong** and the reviews caught both: item 9's budget
  `max(batch, owed)` pruned a whole backlog under the commit mutex (539 ms for a one-row
  commit; amended, row 110), and the follow-up to item 3 removed a concurrent creator's
  directory (replaced, row 111).
- **Three items were added:** 17 (the engine defect behind the facet test's flakiness), 25
  (`open` removed foreign `*.tmp` and `wal-spare-*` files) and 26 (a failed checkpoint left
  the WAL mark advanced).
- **Item 23 needed a change of the harness's count**, not only of the test: a skipped slot
  counts when its scheduled time lies in the window. It corrects what the paced run reports
  at a window's edges (up to ±10 % of the skipped count before).
- **Size:** production lines 58 274 by `count-lines.sh` (+361 in this phase; estimated +240),
  tests 71 162 (+2 336; estimated +660). The test estimate missed the review rounds' tests.

**Accepted residuals** (rows 109, 111, 112): `create` trusts an exact engine name;
`StdVfs::list` shows regular files only; after a directory cleanup that could not run, a
retry guarantees only the sync of `dir`'s parent; a concurrent opener that found a directory
another call made and then removed after its failed sync returns `Ok` and fails at its first
file creation; the online-index facet test rebuilds up to 1 000 times for a non-empty attach
tail (no hook between catch-up and attach).

**Retro.** Fresh reviewers with mutants found what the author's tests did not in every
batch; the cost was a fix round as large as the batch. A spec that gives a formula inside a
latency-critical section should state the latency it must keep (item 9). One writer and one
reviewer build at a time was the disk's limit, so reviews ran serially.
