# Phase 29c — The foundation crate and the index crate

- **Status:** Draft
- **Log:** `docs/specs/logs/phase-29c-log.md`
- **Plan section:** [P3 plan, Phase 29](../p3-plan.md#phase-29--deletion-and-crate-boundaries)
  (rows 82, 87 and 90)
- **ADRs:** [0041](../adr/0041-foundation-crate-and-index-crate.md) (new); amends 0031 (a
  line-number citation), 0016 and 0035 (where the code they describe lives)
- **References:** none studied. The phase relocates NexDB's own index code; the one new
  interface (`RowSource`) abstracts an existing internal trait.
- **Depends on:** Phase 29b closed (`index.rs` split into `index/`, `nexdb_lsm::memtable`).
- **Gate for every claim:** local checks only, until GitHub Actions starts jobs (row 81).

## Goal and exit criteria

Carry out the user's decision (row 87): indexes and facets leave `nexdb-txn` by a full
extraction, on a foundation crate below both. Unlike 29b, this phase contains changes that are
not moves. They are done first, in place, each pinned by named tests, so that the moves
themselves stay mechanical.

1. **`nexdb-base` exists** and holds the loom switch, the lock framework with the
   commit-section flag and rollover state, the clock, `RootCell` and the commit stream
   (ADR 0041 decision 1). `nexdb-txn` has no `sync.rs`, `locks.rs`, `clock.rs` or `stream.rs`
   of its own beyond re-exports.
2. **`nexdb-index` exists** and holds what ADR 0041 decision 3 lists. It names no engine type
   and does not depend on `nexdb-lsm`.
3. **What stays in `nexdb-txn` is engine glue as ADR 0041 decision 4 defines it,** and the
   log states its size, block by block.
4. **No behaviour change beyond the named cuts:** the differentials (debug and release), the
   loom models (43 tests), the crash campaign and the index tests pass; every move commit
   passes `scripts/check-move.sh`.
5. **`nexdb-txn`'s public API is unchanged:** `nexdb-query` and `nexdb-bench` compile without
   an edit other than what a moved test helper requires.
6. **`EngineInner`'s 48 fields are grouped** into owned subsystem structs.
7. **`SyncWriter::as_any_mut` is gone.**
8. **Commit latency is reported before and after** (cross-crate calls on the commit path).

## Scope

In: the above. Out:

- Moving the glue through host traits (ADR 0041 decision 4).
- Unifying the foundation's loom switch with `nexdb_lsm::memtable::sync`.
- Methods moving from `EngineInner` to the subsystem structs: only field paths change here.

## Design

### Cuts, in place in `nexdb-txn`, before any move

Order as listed. "Logic-free" means re-typing only. A cut that is not logic-free says what can
differ at run time. Each cut is one commit (B13 is two) and its pin runs before the push.

| # | Cut | New shape | Logic-free? | Pinned by |
| --- | --- | --- | --- | --- |
| B1 | Rollover state beside the section flag | `Rollover`, `ROLLOVER`, `reset_rollover` become private items of `locks.rs`, with `pub fn rollover() -> Rollover` and `pub fn set_rollover(Rollover)` for `CheckedVfs` (which stays in the engine). `enter` and `SectionGuard::drop` keep their statements, order and `cfg`s | Yes | **New tests, written first:** nested (arm inside a section, enter and drop `enter_cross_check`, the next `sync_dir` is flagged; and the mirror); unwind (a panic after arming; the next section's `sync_dir` is flagged). Existing: `the_rollover_state_is_reset_between_sections`, `the_wal_is_the_commit_sections_only_io`, `a_directory_sync_not_after_a_new_wal_segment_is_an_engine_bug` |
| B2 | Re-homing inside the crate | `WaitHistogram` → `locks.rs`; `publish_to` → `stream.rs`; `RootCell` → a new `cell.rs`; `RepId` → `root.rs`; `PoisonOnUnwind` → `lib.rs` (it is the engine's poison flag and stays) | A move | `check-move.sh`; `an_authority_panic_poisons`; `loom_handover_attach_misses_no_commit` |
| B3 | `Applied` out of the writer | `IndexWriter::apply_mutation(&mut self, ts, m: &RowMutation, row: Option<&Row>) -> u64`, likewise `apply_position` and `unchanged`; a private `after_image(m, image)` equal to today's `put_row(m).or(image)` | Yes: the writer reads only the mutation and the row | `dirty_on_change_matches_a_model_on_every_storage`, `seven_positions_one_scan_one_apply_and_the_patch_rule`, `unchanged_puts_leave_the_dirty_set_alone`, `two_positions_replay_and_settle_equal_a_fresh_build` |
| B4 | Retained and delta types | `RetainedValues`, `RetainedBatch`, `IndexDelta` are defined in the files that will move; `authority.rs` keeps `pub use` | Yes | Compile |
| B5 | Keep sets from a batch | `row_keeps_bounded(&dyn Gc, …)` becomes `keeps_of(retained: RetainedBatch, position: &BitmapColumn) -> Keeps`. `prune_position` calls `gc.retained_values(…)` itself, at the same point (after the hook, before the section), with the same arguments and the same error path, then `keeps_of` | Yes | `a_row_changed_after_its_keep_set_is_skipped`, `a_split_row_leaves_d_only_if_the_last_keep_set_keeps_every_code`, `a_read_error_ends_an_index_prune_pass`, `banded_reads_and_prunes_take_the_band`, `per_row_prune_matches_p0_dirty_set`, `loom_per_row_prune_skips_rows_changed_after_capture`, `loom_retained_values_capture_is_covered` |
| B6 | `RowSource` | The trait below; settle, build and the facet rechecks become generic over `R: RowSource + ?Sized`; `nexdb-txn` implements it for `dyn TableReader` by one call of the same reader method each | Yes: a type parameter with an associated cursor type; no added dispatch or allocation; the same reads at the same points under the same locks | `two_positions_replay_and_settle_equal_a_fresh_build`, `multi_column_and_banded_index_files_load_at_open`, the settle tests of `index_file_tests.rs`, `tests/persisted_recovery.rs`, `tests/read_errors.rs` |
| B7 | The build's row loop | `IndexWriter::build_from<R: RowSource + ?Sized>(shared, stats, limit, tb, rows: &R, work_batch) -> Result<IndexWriter>`; `SyncBuild`, `IndexBuild` and the test `LogBuild` stay in the engine | Yes, except that `debug_assert_readable(tb)` runs just before the call instead of just after the writer is created (debug builds; nothing runs between) | `handover_builds_stream_within_two_chunks`, `concurrent_commits_during_a_build_are_neither_lost_nor_doubled`, `tests/index_differential.rs` |
| B8 | `as_any_mut` | `SyncWriter::index_writer(&mut self) -> Option<&mut IndexWriter> { None }`, overridden by `IndexWriter` (both end up in `nexdb-index`, so the direction is right) | Yes | `a_panic_in_a_prune_install_disconnects_the_index`, `per_row_prune_matches_p0_dirty_set` |
| B9 | The prune hook's storage | `PruneHook` takes `&EngineInner`, so it cannot live in `IndexShared` once that moves. It moves to a `testing`-gated `EngineInner` map keyed by `IndexId`; the hook's type and `set_index_prune_hook`'s signature stay | **No, in test builds only:** one engine-wide leaf mutex per prune batch instead of a per-index one; the hook is removed when its index is dropped (it used to die with its `IndexShared`); a hook can be set before its index exists. Production builds have no hook | The prune-hook tests of `tests/index.rs`; **new:** a hook set on an index that is dropped and recreated under the same name does not fire for the new index |
| B10 | Injection | `injection_point`, `INJECT`, `with_injection`, `INJECTED_PANIC` are not reshaped; the `#[cfg(test)]` `install_panic` field becomes a `testing`-gated field with a setter | Yes | `panic_injection_disconnects_and_rebuilds_the_index`, `a_panic_in_apply_disconnects_only_that_writer`, `exhausted_value_codes_disconnect_the_index` |
| B11 | Options for loading | `LoadOptions { load, max_codes, work_batch }`, built by `recovery.rs` from 29a's `EngineConfig` accessors; `end_replay<R: RowSource + ?Sized>(…, authority: &dyn Fn(TableId) -> Arc<R>, opts: &LoadOptions, …)` | Yes | `tests/persisted_recovery.rs`, `tests/persisted_crash.rs` |
| B13 | Facet algebra out of the transaction (two commits: plan and sets; then counts, scan and candidates) | `FacetPlan::new(table, request, index_def: &dyn Fn(IndexId) -> Result<IndexDef>)`; `FacetSets::new(plan, request, roots)`; `OwnRow { id, row: Option<&Row> }`; `facet_counts<R: RowSource + ?Sized>(plan, sets, request, table, read_ts, own, rows) -> Result<(FacetCounts, usize)>` and likewise the bitmap scan, the candidates and the estimates. `Txn` keeps the read guard, the catalog lookups, the root capture loop with its hook and counter, the write-set walk, the fetch and merge | **Mostly.** A second lookup of the table definition disappears (a transaction's catalog snapshot is immutable, so it cannot answer differently). The transaction's own rows are collected as `Option<&Row>` before the call. About 450 lines change home inside the crate: **the cut most likely to hide a behaviour change** | `facet_histories_match_the_model_on_every_storage`, `facet_sel_multi_completes_and_equals_single_column_indexes`, `tests/facets.rs`, `tests/facet_cross_check.rs`, `tests/facet_positions.rs`, the facet tests of `nexdb-query`; all in debug **and** release, default, tiny and column configurations |
| B14 | Ordered core | `OrderedIx::of_table` becomes a free function in the engine (its one caller names the catalog) | Yes | `ordered_index_histories_match_the_model_on_every_storage`, `ordered_index_queries_match_the_reference_on_every_storage`, `tests/ordered_indexes.rs` |
| B15 | The freshness check | The comparison of a writer with a freshly built one becomes `compare_with_fresh(writer, fresh, index, ts) -> Result<(), String>` beside the writer (gated); the engine's `check_bitmap_index_fresh` builds `fresh`, takes the section and rechecks `visible_ts` | Yes | The crash campaign (it calls the check after every recovery) |
| B16 | Testing surface | The helpers the staying engine tests use (`image`, `check_rules`, `exact_root`, the accessors listed in the log) change from `cfg(test)` to `cfg(feature = "testing")` `pub`; the 25–35 test sites that touch private writer fields use accessors | Test-only | The index test modules |
| B17 | Visibility and inlining | `pub` with doc comments on what will cross a crate; `#[inline]` on `ranked`, `RankGuard::drop`, `in_commit_section`, `enter`, `SectionGuard::drop`, `reports_work`, the `MonoTime` methods, `PBitmap::contains` and `len` | Yes | The no-feature clippy and documentation builds |

```rust
// nexdb-index::source
pub trait RowSource {
    type Chunks<'a>: RowChunks where Self: 'a;
    /// One row at `ts` (the table reader's `get`).
    fn row(&self, ts: Timestamp, id: RowId) -> Result<Option<Row>>;
    /// Every row at `ts`, in row-id order (the reader's full row scan).
    fn rows(&self, ts: Timestamp) -> Result<Self::Chunks<'_>>;
    /// The given rows' columns as a batch (the reader's projected `multi_get`).
    fn columns(&self, ts: Timestamp, ids: &[RowId], def: &TableDef, columns: &[ColumnId])
        -> Result<Batch>;
}
pub trait RowChunks { fn next_rows(&mut self, max: usize) -> Result<RowChunk>; }
pub struct RowChunk { pub rows: Vec<(RowId, Timestamp, Row)>, pub more: bool }
```

The errors are `nexdb_core::Result` throughout. The implementation for `dyn TableReader` is
allowed by the orphan rule (the trait object of a local trait is a local type).

### The foundation move

Two move commits after the cuts: `nexdb-base` is created with `sync` and `clock`; then
`locks`, `cell` and `stream`. `nexdb-txn` keeps `pub mod clock`, `pub mod locks` and
`pub mod repr` as paths; `locks` re-exports exactly `BUCKETS`, `LockClass`, `LockStats`,
`LockStatsSnapshot`, `WORK_BOUND` and `rank`. The commit-section functions are `pub` and
`#[doc(hidden)]` in the foundation.

- `Subscription::new` and `Published::without_patches` are compiled only for loom tests
  today. In a library that condition is false for the loom models of the crates above, so
  they become plain `pub` constructors (two trivial functions; not hooks).
- The foundation depends on `loom` under `cfg(loom)` as a normal dependency, as the LSM's
  memtable does. `nexdb-txn`'s non-test code then names no `loom::` path.
- A foundation unit test pins B1 after the move: `set_rollover(Armed)` in a section, drop the
  guard, `rollover() == Idle`; the same on entry.

### The index moves

Four move commits, each checked by `check-move.sh`:

| Commit | Modules of `nexdb-index` | From |
| --- | --- | --- |
| I1 | `pmap`, `pbitmap` (with their tests; the path `pmap::tests::grows_and_drains` in `.config/nextest.toml` stays valid) | `pmap.rs`, `pbitmap.rs` |
| I2 | `rep` (`RepId`, `Root`, `LiveRoot`, `HasLower`, `Lifecycle`, `RepControl`, `RepShared`); `persist`; `sync_rep` (`SyncWriter`, `Retired`, `SyncReps`, `SyncStats`, `Episode`, the injection items); `attach` (`catch_up`, `try_attach`, `Attach`); the four framework loom models; the `LogWriter` test double into `testing` | `root.rs`, `repr.rs`, `persist.rs`, `synchronous.rs`, the non-engine half of `handover.rs` |
| I3 | `root`, `codes`, `shared`, `writer`, `writer::prune`, `keep`, `source`, `loaded`, `file`, `recovery` (from `loaded.rs`) | `index/{root,codes,shared,writer,writer/prune}.rs`, `index_file.rs`, `loaded.rs` |
| I4 | `facets` (request types and the algebra of B13), `ordered` (the core of `ordered.rs`) | `facets.rs`, `ordered.rs` |

A last commit removes the temporary re-exports that nothing uses, and updates the README's
crate table and the invariant text that cites `repr.rs`, `AGENTS.md` and `ci.yml` (the loom
command gains `-p nexdb-index`; 43 tests), `scripts/check-disallowed.sh` (the slot rule also
scans `crates/nexdb-index/src`), `scripts/count-lines.sh` (the new crates; the support list
gains `crates/nexdb-index/src/testing.rs`) and the ADR amendments.

**Features.** `nexdb-index/testing` (with the self dev-dependency of 29a's pattern);
`nexdb-txn/testing` enables it. Behind it: the writer's and loaded writer's images, rule
checks and accessors, `compare_with_fresh`, `LiveRoot::arc`, the `LogWriter` family.

**Tests.** Move with their code: the unit tests of `pmap`, `pbitmap`, `persist`, `locks`,
`clock`, and the four loom models that use only `SyncReps`, `try_attach`, `Subscription`,
`publish_to` and `LogWriter`. Stay in `nexdb-txn` because they create an engine: the 25 tests
of the index test module, the 32 of `index_file_tests.rs` (its `mod` declaration moves to an
engine module; its path in `count-lines.sh` stays), the non-loom tests of the synchronous and
handover modules, the four index loom models and `loom_read_guard`.

### What stays (criterion 3)

| Block | Holds | About (prod. lines) |
| --- | --- | --- |
| `index/maintain.rs` | `maintain_index`, `prune_indexes`, `prune_index`, **`prune_position`** (the pass loop: root load, batch selection, retained values, the maintenance section, the install under `catch_unwind`, retire or disconnect), `request_rebuild`, `index_states`; `IndexBuild` | 250 |
| `index/read.rs` | The transaction's bitmap reads: validation, the coverage wait, the dirty recheck against the store, the write-set overlay, `merge_*` | 390 |
| `facets.rs` | The transaction's facet and bitmap-scan entry points around the algebra | 200 |
| `ordered.rs` | The transaction's ordered-index reads over the LSM index trees | 250 |
| `handover.rs` | `SyncBuild`, **the handover state machine** (`handover_step`, `handover_attempt`, retries, restarts, `request_sync_rebuild`) | 220 |
| `build.rs` | The online ordered-index build | 580 |

The log records the real figures after the moves. These blocks are not thin: three hold
protocol logic. ADR 0041 decision 4 says why they stay.

### `EngineInner` grouping (criterion 6)

Seven commits, one per group, each changing only the struct, its constructor in `open.rs` and
field paths (`self.x` → `self.group.x`); smallest blast radius first.

| Group | Fields |
| --- | --- |
| `hooks: Hooks` (the whole field is `testing`-gated) | `checkpoint_hook`, `capture_probe`, `backup_hook`, `build_hook`, `create_index_hook`, and B9's prune hooks |
| `builds: IndexBuilds` | `builds`, `build_failures` |
| `tasks: Tasks` | `executor`, `weak`, `background`, `tasks`, `storage_tasks`, `_clock_wake` |
| `checkpoint: Checkpoints` | `checkpoint_run`, `manifest`, `checkpoint_wal_mark`, `capture_steps` |
| `snapshots: Snapshots` | `registry`, `conflict_horizon`, `version_horizon`, `gc`, `retention`, `next_txn_id` |
| `reps: Representations` | `indexes`, `index_stats`, `sync_stats`, `maintenance` |
| `commit: CommitPipeline` | `commit` (renamed `section`), `leader`, `wal_spare`, `visible_ts`, `assigned_ts`, `durable_ts`, `lowest_pending_sync`, `priority_gate`, `maintenance_waiting`, `wal_appended`, `anatomy`, `commit_times` |
| top level (9) | `config`, `vfs`, `locks`, `catalog`, `poisoned`, `close`, `lsm_env`, `recovery`, `dir_lock` |

Field order inside a group keeps the relative order the fields have today, so drop order
within a group is unchanged; the groups are declared in `EngineInner` in the order of their
first field today. Where two fields of different groups have a drop-order dependence (the
implementer checks `Drop` impls and `Engine::drop`'s explicit sequence), the log names it and
the group order respects it. Phase 30b builds its maintenance driver on `tasks`.

### Latency report (criterion 8)

Before B1 and after the last commit, on the session host, release build without `testing`:
`commit-disk` and `latency` at their smoke scales, median of five runs each. Reported in the
log beside each other. Not a gate (P3 has no performance gate); a difference above 5 % is
investigated (the `#[inline]` list) and the result recorded either way.

## Test plan

| Criterion | Check |
| --- | --- |
| 1, 2 | `cargo tree -p nexdb-index` shows no `nexdb-txn` and no `nexdb-lsm`; the files are gone from `nexdb-txn` |
| 3 | The residue table in the log, from `count-lines.sh` and `wc` per block |
| 4 | Each cut's pins before its push; `check-move.sh` on B2 and every move; at each batch gate the full checks, the differentials also in `--release`, the loom command (43), the crash campaign |
| 5 | `git diff` of `crates/nexdb-query` and `crates/nexdb-bench` over the phase is empty or listed in the log with the reason |
| 6 | The suite; `EngineInner` has 9 top-level fields and 7 groups |
| 7 | `as_any_mut` is not in `crates/` |
| 8 | The two sets of figures in the log |

## Open questions

None.

## Work items

Status: `Pending` → `Implemented` → `Reviewed`. Trailer `Work-Item: phase-29c/<#>`.

| # | Item | Acceptance criteria | Est. moved / prod / test | Depends on | Status | Commits |
| --- | --- | --- | --- | --- | --- | --- |
| 1 | The "before" latency figures; B1 with its new tests; B2; B3 | Criterion 4 for these cuts | 120 / +40 / +60 | — | Pending | |
| 2 | B4–B9, B11 | Criterion 4; criterion 7 (B8) | 0 / +220 / +40 | 1 | Pending | |
| 3 | B10, B13 (two commits), B14, B15 | Criterion 4 | 450 (in crate) / +120 / +20 | 2 | Pending | |
| 4 | B16, B17 | The no-feature builds | 0 / +150 / 200 changed | 3 | Pending | |
| 5 | `nexdb-base`: two move commits; ADR 0041 accepted before this item | Criterion 1 | 770 / +40 / 0 | 4 | Pending | |
| 6 | `nexdb-index`: I1, I2 | Criterion 2 in part | 1 950 / +40 / 925 moved | 5 | Pending | |
| 7 | `nexdb-index`: I3, I4; the closing commit; ADR amendments; the "after" figures | Criteria 2, 3, 5, 8 | 2 950 / +40 / 500 moved | 6 | Pending | |
| 8 | `EngineInner` grouping, seven commits | Criterion 6 | 0 / +60 / 0 | 7 | Pending | |

Review batches: item 1 at `ultra` (commit-section state, the synchronous apply path); item 2
at `ultra` (keep sets decide which old versions stay visible; recovery's settle and load);
items 3–4 at `high` with the differentials in debug and release; item 5 at `high` with
`check-move.sh`; item 6 at `ultra` (the publication protocol changes home; `check-move.sh`
and loom); item 7 at `high` with `check-move.sh` (the index file reader is a format trust
boundary, moved byte-identical; the reviewer confirms with the script); item 8 at `high`.
Each batch's done gate is one run of the full checks with `--no-fail-fast`.

## Cut rules

No item is cut by the coordinator (exit criterion 3 and row 87). The phase is over the
process's size for one phase by moved lines (about 5 200) but adds under 500 production lines;
it stays one phase because the cuts and the moves are one design under one ADR, and its eight
items are reviewed in seven batches. Stop rules for the coordinator:

- A cut whose pin fails, or that needs a run-time difference this spec does not name, stops;
  the coordinator narrows it here (a logged contract change) or asks the user.
- If B13 cannot keep its differentials green in every configuration, the facet algebra stays
  in `nexdb-txn` for this phase **only after asking the user** (it narrows row 87).
- A move commit that `check-move.sh` rejects is not pushed.

## Outcome and retro

Filled in at phase close.
