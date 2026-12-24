# Phase 29c — The foundation crate and the index crate

- **Status:** Approved (2026-11-26, by the coordinator under delegation, decision-log row 92; two review rounds, log)
- **Log:** `docs/archive/phases/logs/phase-29c-log.md`
- **Plan section:** [P3 plan, Phase 29](../p3-plan.md#phase-29--deletion-and-crate-boundaries)
  (rows 82, 87 and 90)
- **ADRs:** [0041](../../adr/0041-foundation-crate-and-index-crate.md) (new; **accepted before
  item 1 starts**); dated amendments, each in the commit that moves the code it describes, to
  0016, 0019, 0022, 0024, 0029, 0030, 0031, 0032 and 0035 (ADR-0041's header says what each
  says; a cut that changes what an ADR describes amends it in the cut's commit)
- **References:** none studied. The phase relocates RizzDB's own index code; the one new
  interface (`RowSource`) narrows an existing internal trait.
- **Depends on:** Phase 29b closed (`index.rs` split into `index/` with each moving type in
  its own file, `rizzdb_lsm::memtable`, `scripts/check-move.py`).
- **Gate for every claim:** local checks only, until GitHub Actions starts jobs (row 81).

## Goal and exit criteria

Carry out the user's decision (row 87): indexes and facets leave `rizzdb-txn` by a full
extraction, on a foundation crate below both. Unlike 29b, this phase contains changes that are
not moves. They are done first, in place, each pinned by named tests, so that the moves
themselves stay mechanical.

1. **`rizzdb-base` exists** and holds what ADR-0041 decision 1 lists; `rizzdb-txn` keeps only
   re-exports of it.
2. **`rizzdb-index` exists** and holds what ADR-0041 decision 3 lists. It names no engine type
   and does not depend on `rizzdb-lsm`; the dependency lint of ADR-0041 decision 2 passes.
3. **The residue in `rizzdb-txn` is the closed list of ADR-0041 decision 4:** the five files
   of "What stays" within their caps (1 550 production lines in all, outside `build.rs`), and
   no other production file of `rizzdb-txn` calls `install_prune`, `apply_mutation`,
   `settle*`, `keeps_of` or `select_batch` (a `grep`, recorded in the log).
4. **No behaviour change beyond the named cuts:** the differentials (debug and release;
   default, tiny and column configurations), the loom models (43 tests, warning-free), the
   crash campaign and the index tests pass; every move commit passes `check-move.py`.
5. **`rizzdb-txn`'s public API is unchanged:** `rizzdb-query` and `rizzdb-bench` compile without
   an edit other than a moved test helper's path.
6. **The index crate tests its own file format:** the decode-rule tests of the index file run
   in `rizzdb-index`.
7. **`EngineInner`'s fields are grouped** into owned subsystem structs.
8. **`SyncWriter::as_any_mut` is gone.**
9. **Commit latency is reported before and after** (cross-crate calls on the commit path).

## Scope

In: the above. Out:

- Moving the prune pass, the handover state machine or the transaction's read methods through
  host traits (ADR-0041 decision 4).
- Unifying the foundation's loom switch with `rizzdb_lsm::memtable::sync`.
- Methods moving from `EngineInner` to the subsystem structs: only field paths change here.

## Design

### Cuts, in place in `rizzdb-txn`, before any move

Order as listed. "Logic-free" means re-typing only; a cut that is not logic-free says what can
differ at run time. Each cut is one commit (B13 is two); its pins run before its push. Where a
pin calls a function the cut renames, the cut edits the pin and the log lists it.

| # | Cut | New shape | Logic-free? | Pinned by |
| --- | --- | --- | --- | --- |
| B1 | Rollover state beside the section flag | `Rollover`, `ROLLOVER`, `reset_rollover` become private items of `locks.rs`, with `pub fn rollover()` and `pub fn set_rollover(Rollover)` (both unconditional) for `CheckedVfs`, which stays in the engine. `ROLLOVER` stays a `std::thread_local!` in every build; `reset_rollover` keeps its `cfg(not(loom))`; `enter` and `SectionGuard::drop` keep their statements, order and `cfg`s | Yes | **New tests, written first, each asserting today's outcome as recorded before the cut:** (i) arm inside a section, enter and drop `enter_cross_check`, then `sync_dir` in the section; (ii) a panic after arming, then the next section's `sync_dir`. Existing: `the_rollover_state_is_reset_between_sections`, `the_wal_is_the_commit_sections_only_io`, `a_directory_sync_not_after_a_new_wal_segment_is_an_engine_bug` |
| B2 | Re-homing inside the crate | `WaitHistogram` → `locks.rs`; `publish_to` → `stream.rs`; `RootCell` → a new `cell.rs`; `RepId` → `root.rs`; `PoisonOnUnwind` → `lib.rs` (the engine's poison flag; it stays) | A move | `check-move.py`; `an_authority_panic_poisons`; `loom_handover_attach_misses_no_commit` |
| B3 | `Applied` out of the writer | `IndexWriter::apply_mutation(&mut self, ts, m: &RowMutation, row: Option<&Row>) -> u64`, likewise `apply_position` and `unchanged`; a private `after_image(m, image)` equal to today's `put_row(m).or(image)` | Yes: the writer reads only the mutation and the row | `dirty_on_change_matches_a_model_on_every_storage`, `seven_positions_one_scan_one_apply_and_the_patch_rule`, `unchanged_puts_leave_the_dirty_set_alone`, `two_positions_replay_and_settle_equal_a_fresh_build` |
| B4 | Retained and delta types | `RetainedValues`, `RetainedBatch`, `IndexDelta` (plain data) are defined in the files that will move; `authority.rs` keeps `pub use`, so the storage traits and the three storages that build them are unchanged (ADR-0024 is amended when they move) | Yes | Compile |
| B5 | Keep sets from a batch | `row_keeps_bounded(&dyn Gc, …)` becomes `keeps_of(retained: RetainedBatch, position: &BitmapColumn) -> Keeps`. `prune_position` calls `gc.retained_values(…)` itself at the same point (after the hook, before the section) with the same arguments and error path, then `keeps_of` | Yes | Through the engine's path: `per_row_prune_matches_p0_dirty_set`, `a_read_error_ends_an_index_prune_pass`, the hook tests of `tests/index.rs` (`change_in_first_prune_step` and its neighbours). The three unit tests that call `row_keeps_bounded` directly are edited to call `keeps_of` (listed) |
| B6 | `RowSource` | The trait below; settle and build become generic over `R: RowSource + ?Sized`; `rizzdb-txn` implements it for `dyn TableReader` by one call of the same reader method each. `RowChunk` drops `examined_through` on purpose (settle and build do not use it); the adapter keeps `.into_batch().expect("a projected read")` | Yes: a type parameter with an associated cursor type; no added dispatch or allocation; the same reads at the same points under the same locks | `two_positions_replay_and_settle_equal_a_fresh_build`, `multi_column_and_banded_index_files_load_at_open`, the settle tests of `index_file_tests.rs`, `tests/persisted_recovery.rs`, `tests/read_errors.rs` |
| B7 | The build's row loop | `IndexWriter::build_from<R: RowSource + ?Sized>(shared, stats, limit, tb, rows: &R, work_batch) -> Result<IndexWriter>`; `SyncBuild`, `IndexBuild` and the test `LogBuild` stay in the engine | Yes, except that `debug_assert_readable(tb)` runs just before the call instead of just after the writer is created (debug builds; nothing runs between) | `panic_injection_disconnects_and_rebuilds_the_index`, `two_positions_replay_and_settle_equal_a_fresh_build`, `tests/index_differential.rs`, `handover_builds_stream_within_two_chunks`; **new:** a test that builds through `IndexBuild` and compares the writer's image with a replayed one |
| B8 | The prune install step | See "B8" below. `SyncWriter::as_any_mut` goes: a provided method `SyncWriter::index_writer(&mut self) -> Option<&mut IndexWriter>` (`#[doc(hidden)]`, default `None`, overridden by `IndexWriter` only; the test double `LogWriter` keeps the default) is used by the step and by the engine's gated test support (`check_bitmap_index_fresh`, the tests' `with_writer`). The module doc of `synchronous.rs` that says the framework never names the index types is rewritten in this commit, with the amendments to ADR-0016 and ADR-0035 | **Order kept, not re-typing:** the same statements move into one function, and five loom models are rewired to call it. What could differ: where `catch_unwind` sits relative to the section guard, and what is freed inside the section. "B8" and "Unchanged orders" fix both | `a_panic_in_a_prune_install_disconnects_the_index`, `per_row_prune_matches_p0_dirty_set`, `a_row_changed_after_its_keep_set_is_skipped`, `a_split_row_leaves_d_only_if_the_last_keep_set_keeps_every_code`, `banded_reads_and_prunes_take_the_band`; the four models of `index::loom_tests` and the prune model of `loom_read_guard`, which now run the real step (loom run time before and after in the log; `preemption_bound` stays 3) |
| B9 | The prune hook | The hook stays in `IndexShared` (testing-gated) but stops naming the engine: `Mutex<Option<Box<dyn FnMut(&[u64]) + Send>>>`. `set_index_prune_hook` keeps its signature and wraps the caller's `FnMut(&EngineInner, &[u64])` in a closure that upgrades the engine's weak reference with `expect("the engine is alive during its own prune")` (every caller of the pass holds the engine; a silent skip could make a hook test vacuous). The `PruneHook` alias, which names `EngineInner`, moves to `index/maintain.rs`. Storage, lock scope and lifetime are today's | Yes | The hook tests of `tests/index.rs` |
| B10 | Injection | `injection_point`, `INJECT`, `with_injection`, `INJECTED_PANIC` are not reshaped; the `#[cfg(test)]` `install_panic` field becomes a `testing`-gated field with a setter | Yes | `panic_injection_disconnects_and_rebuilds_the_index`, `a_panic_in_apply_disconnects_only_that_writer`, `exhausted_value_codes_disconnect_the_index` |
| B11 | Options for loading | `LoadOptions { load, max_codes, work_batch }`, built by `recovery.rs` from 29a's `EngineConfig` accessors; `end_replay<R: RowSource + ?Sized>(…, authority: &dyn Fn(TableId) -> std::sync::Arc<R>, opts: &LoadOptions, …)` (`std`'s `Arc`, as today, not the loom switch's) | Yes | `tests/persisted_recovery.rs`, `tests/persisted_crash.rs` |
| B13 | Facet algebra out of the transaction (two commits: plan and sets; then counts, scan and candidates) | See "B13" below | **Mostly;** the differences are listed there. About 450 lines change home inside the crate: **the cut most likely to hide a behaviour change** | `facet_histories_match_the_model_on_every_storage`, `facet_sel_multi_completes_and_equals_single_column_indexes`, `tests/facets.rs`, `tests/facet_cross_check.rs`, `tests/facet_positions.rs`, `tests/read_errors.rs`, the facet tests of `rizzdb-query`; all in debug **and** release, in the default, tiny and column configurations |
| B14 | Ordered core | `OrderedIx::of_table` becomes a free function in the engine (its one caller names the catalog) | Yes | `ordered_index_histories_match_the_model_on_every_storage`, `ordered_index_queries_match_the_reference_on_every_storage`, `tests/ordered_indexes.rs` |
| B15 | The freshness check | **A negative test first:** flip one bit in a writer and expect `check_bitmap_index_fresh` to report it (today nothing shows the check can fail). Then the comparison of a writer with a freshly built one becomes `compare_with_fresh(writer, fresh, index, ts) -> Result<(), String>` beside the writer (gated); the engine's function builds `fresh`, takes the section and rechecks `visible_ts` | Yes | The new test; the crash campaign (it calls the check after every recovery) |
| B16 | Testing surface | The list under "Features and tests" below. Gates that are `cfg(all(test, not(loom)))` today become `cfg(all(feature = "testing", not(loom)))`, so nothing new compiles under loom | Test-only | The index test modules; the loom command, warning-free |
| B17 | Visibility and inlining | `pub` with doc comments on what will cross a crate; `#[inline]` on `ranked`, `RankGuard::drop`, `LockClass::rank`, `LockStats::enabled`, `in_commit_section`, `enter`, `SectionGuard::drop`, `reports_work`, the `MonoTime` methods, `IndexRoot::position`, the `RepControl` getters, `Subscription::disconnected`, `PBitmap::contains` and `len` | Yes | The no-feature clippy and both documentation builds |
| B18 | Index-file decode tests without an engine | The tests of `index_file_tests.rs` that use an `Engine` only to obtain an `IndexShared`, a header and an expectation (the decode rules X1–X11, `every_truncation_and_bit_flip_is_rejected`, the crafted-file tests) build those directly (`IndexShared::new(def, defaults)`); tests that need a real engine stay as they are, in a second file | Test-only: the same assertions on the same bytes | The tests themselves; the count of tests before and after, per file, in the log |

```rust
// rizzdb-index::source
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

Errors are `rizzdb_core::Result` throughout. The implementation for `dyn TableReader + '_`,
with `Chunks<'a>` wrapping the reader's boxed cursor, is allowed by the orphan rule and works
with `R: ?Sized`.

**B8.** In the index crate, beside the prune code:

```rust
pub fn install_step(
    sync: &mut SyncReps, rep: RepId, epoch: u64, shared: &IndexShared, position: usize,
    horizon: Timestamp, rows: &[u64], keeps: &Keeps, cursor: PruneCursor, max: usize,
    locks: &LockStats, sync_stats: &SyncStats,
) -> InstallOutcome;
pub enum InstallOutcome { Installed { next: PruneCursor, done: Installed }, Skipped, Disconnected }
```

The step is everything `prune_position` does today between taking the maintenance section
and leaving it, in today's order: take the retired list out of the set → `catch_unwind` over
{the epoch equals the captured one → `get_mut` → `index_writer` → `install_prune` → publish
if the install changed the root} → on success put the retired list back and record the
install; when no writer or another epoch is found put it back and return `Skipped`; on a
panic disconnect, put the list back, retire the representation and count the disconnect.
Invariants the cut keeps and the review checks:

- The step never drops a `Retired`, a `Keeps` or the section guard: `keeps`, the batch and the
  row ids are borrowed, so they are freed by the pass after the section as today; retired
  roots go back into the set, so the commit guard frees them after the mutex (ADR-0016
  decision 6).
- The `catch_unwind` is strictly inside the guard and nothing outside it can panic, so an
  install panic never poisons the commit mutex; there is no `PoisonOnUnwind` on this path.
- The pass keeps: root load → `select_batch` → the hook (hook mutex held, no section) →
  `retained_values` → `keeps_of` → the episode's start on the first install →
  `maintenance_section` → the step → its own counters (`prunes_skipped` on `Skipped`, the
  per-position install and row counters on `Installed`) → the guard dropped → the cursor
  advanced. The episode outlives the guard.
- **The loom models.** `Model.section` becomes a mutex over a `SyncReps` holding the writer;
  model commits go through `SyncReps::apply`; after unlocking, the model drops what
  `take_retired` returns, as the commit guard does, so the schedule still covers
  drop-after-unlock; the model keeps its own index statistics handle. `IndexWriter::for_tests`
  and `load` are gated on `feature = "testing"` **without** `not(loom)` for this.

**B13.** The index crate gets `FacetPlan::new(table, request, index_def: &dyn Fn(IndexId) ->
Result<IndexDef>)`; `FacetSets::new(plan, request, roots)`; `OwnRow { id, row: Option<&Row> }`;
`facet_counts<R: RowSource + ?Sized>(plan, sets, request, table, read_ts, own, rows: &dyn Fn()
-> Result<std::sync::Arc<R>>) -> Result<FacetCounts>` and likewise the bitmap scan, the candidates and the two estimates.
`Txn` keeps the read guard, the catalog lookups, the root capture loop with its hook and its
counter, the write-set walk, the fetch from the store and the merge. Fixed points:

- The reader for rechecks is obtained **lazily, as today**: the algebra takes a closure that
  yields the `RowSource` and calls it only when the recheck set is not empty.
- `count_index_scan` stays after the fetch from the store, so the counters are unchanged when
  a read fails.
- The number of rows rechecked stays where it is reported today (`FacetCounts::rows_fetched`);
  no second return value.
- The estimates' and candidates' `debug_assert!`s move with the code they guard.
- One lookup of the table definition disappears (the transaction's catalog snapshot is
  immutable and the plan already looked it up before any index lookup, so no error changes
  precedence). The transaction's own rows are collected as `Option<&Row>` before the call.

### Unchanged orders

What the reviewers of items 1, 2 and 6 check against the code before and after:

- **Publish:** `SyncReps::apply` runs for each attached writer in the order and at the point
  of the publish step it has today.
- **Attach:** `try_attach` takes its locks and compares the subscription position in today's
  order.
- **Prune:** as listed under "B8".
- **Commit guard drop:** retired roots taken → the hold counter → the anatomy recorder
  finished → the mutex released → the section flag restored (with the rollover reset) → the
  anatomy recorded → the retired roots dropped.

### The foundation move

Two move commits after the cuts: `rizzdb-base` is created with `sync` and `clock`; then
`locks`, `cell` and `stream`. `rizzdb-txn` keeps `pub mod clock`, `pub mod locks` and
`pub mod repr` as paths; `locks` re-exports exactly `BUCKETS`, `LockClass`, `LockStats`,
`LockStatsSnapshot`, `WORK_BOUND` and `rank`. The commit-section functions are `pub` and
`#[doc(hidden)]` in the foundation.

- `Subscription::new` and `Published::without_patches` are compiled only for loom tests
  today; in a library that condition is false for the loom models of the crates above, so
  they become plain `pub` constructors.
- `loom` is a normal dependency under `cfg(loom)`; `rizzdb-txn`'s non-test code then names no
  `loom::` path. Both new crates have `[lints] workspace = true` and never dev-depend on the
  model (29b, Q3).
- A foundation unit test pins B1 after the move: `set_rollover(Armed)` in a section, drop the
  guard, `rollover() == Idle`; the same on entry.
- `check-disallowed.sh` gains ADR-0041's two rules, each with a fixture: direct normal, dev
  and build edges from `cargo metadata` (a crate's dev edge to itself excepted) show that only
  `rizzdb-txn` depends on `rizzdb-index` and only those two on `rizzdb-base`; and `rizzdb-query`
  and `rizzdb-bench` do not call the `#[doc(hidden)]` methods of the re-exported foundation
  and framework types (`Subscription::{push, cancel, with_locks, new}`,
  `Published::without_patches`, `LockStats`'s lock functions).

### The index moves

Four move commits, each checked by `check-move.py`:

| Commit | Modules of `rizzdb-index` | From |
| --- | --- | --- |
| I1 | `pmap`, `pbitmap` (with their tests; `pmap::tests::grows_and_drains` in `.config/nextest.toml` stays valid) | `pmap.rs`, `pbitmap.rs` |
| I2 | Data that names no writer: `rep` (`RepId`, `Root`, `LiveRoot`, `HasLower`, `Lifecycle`, `RepControl`, `RepShared`); `root`, `codes`, `shared` (without the engine's `Indexes` map, which goes to `index/maintain.rs` first); `file` with the decode tests of B18 (the tests move at I3 with the writer they build, row 122); `persist` | `root.rs`, `repr.rs`, `index/{root,codes,shared}.rs`, `index_file.rs`, `persist.rs` |
| I3 | The writers and the framework, which name each other (`SyncWriter::persist_root` and `index_writer`): `sync_rep` (`SyncWriter`, `Retired`, `SyncReps`, `SyncStats`, `Episode`, the injection items, with the non-engine unit tests of `synchronous.rs`); `attach` (`catch_up`, `try_attach`, `Attach`); `writer`, `writer::prune` (with B8's step), `keep`, `source`, `loaded`, `recovery` (from `loaded.rs`), `check` (the gated images and rule checks); the four framework loom models; the `LogWriter` test double into `testing`. **`AGENTS.md` and `ci.yml` gain `-p rizzdb-index` in the loom command in this commit,** so the moved models never stop running | `synchronous.rs`, the non-engine half of `handover.rs`, `index/{writer,writer/prune,keep,check}.rs`, `loaded.rs` |
| I4 | `facets` (the request types and B13's algebra); `ordered`: `OrderedIx`, `OldEntry`, `IndexWrite`, `Taken`, `TxnIndexes`, `WriteIndexes`, `IndexDelta`, `old_entries`, `replay_deltas`, `IndexKeep` | `facets.rs`, `ordered.rs` |

The engine tests of `synchronous.rs` and `handover.rs` that need an `Engine` stay in
`rizzdb-txn`, in a `sync_tests.rs` beside `handover.rs`. A last commit removes the temporary
re-exports that nothing uses, and updates: the README's crate table and the invariant text
that cites `repr.rs`; `check-disallowed.sh` (the slot rule also scans `crates/rizzdb-index/src`; 29a's
`pub mod testing` rule covers the new crate); `count-lines.sh` (the new crates, their test
files, `crates/rizzdb-index/src/testing.rs` in the support class); the ADR index and
amendments; intra-doc links from `rizzdb-txn` to moved items, in both feature configurations.

### Features and tests

`rizzdb-index/testing` (with the self dev-dependency of 29a's pattern); `rizzdb-txn/testing`
enables it. Behind it, `pub`:

- **Writer:** `IndexWriter::{for_tests, load, replay_exact, settle_loaded, image, image_at,
  check_rules, check_rules_at, heap_bytes, root, set_install_panic}`; read accessors for
  `dirty_values`, `dirty_since`, `bits`, `expected_bits`, `latest`, `codes`, `positions`; one
  mutator for `the_global_bit_count_catches_an_extra_bit_in_a_large_index`; `WriterImage`;
  `exact_root`; `exact_root_codes`; `compare_with_fresh`.
- **Loaded writer:** `LoadedIndexWriter::{from_loaded, apply_replay, image, check_rules,
  writer_image_at, set_code_limit, heap_bytes, root}`.
- **Shared and roots:** a gated `pub` wrapper of `IndexShared::row_code` (`IndexShared::new`
  is production: DDL calls it); `PositionRoot`'s fields through accessors; `LiveRoot::arc`;
  `ROW_CHECK_VALUES`; the writer's statistics handle; the bit mutator (`insert_bit` with
  `position_mut`).
- **File:** the fields of `LoadedIndex` and `LoadedPosition` through accessors;
  `LoadedIndexWriter::from_file`.
- **Framework:** the `LogWriter` family (`Log`, `Entry`, `LogShared`, `LogWriter`, `shared`,
  `quiet_injected_panics`).

Production `pub` because the engine's glue calls them: `select_batch`, `PruneCursor`,
`Installed`, `InstallOutcome`, `install_step`, `Keeps`, `keeps_of`,
`PRUNE_INSTALL_CONTAINERS`, `PRUNE_TRIGGER_MIN`, `IndexRoot`, `PositionRoot`, `position_mut`,
the index file's header, expectation and loaded types with `read_index_file`,
`write_index_file`, `write_index_file_buffered`, `FIXED_LEN` and `READ_SLICE`, `SettlePath`,
`Settled`. The fields that 29b's split made `pub(super)` for the tests return to private in
B16, when the accessors land (once `writer` is a root module of the new crate, `pub(super)`
would mean the whole crate). The implementer may find more test sites than listed (the reviewer counted about
60 private-field touches in the two test files); each added accessor is listed in the log,
and none is added outside the gate.

**Where tests live.** Move with their code: the unit tests of `pmap`, `pbitmap`, `persist`,
`locks`, `clock`, the non-engine tests of `synchronous.rs`, the index file's decode tests
(B18), and the four loom models that use only `SyncReps`, `try_attach`, `Subscription`,
`publish_to` and `LogWriter`. Stay in `rizzdb-txn` because they need an engine: the index test
module, the engine half of `index_file_tests.rs`, the handover tests, the four index loom
models and `loom_read_guard`. After I2 and after I3 the loom command must be warning-free.

### What stays (criterion 3)

| Block | Holds | Cap (prod. lines) |
| --- | --- | --- |
| `index/maintain.rs` | `maintain_index`, `prune_indexes`, `prune_index`, `prune_position`'s pass, `request_rebuild`, `index_states`; `IndexBuild`; the `Indexes` map; the engine half of `check_bitmap_index_fresh` and `set_index_prune_hook` (gated) | 320 |
| `index/read.rs` | The transaction's bitmap reads: validation, the coverage wait, the dirty recheck against the store, the write-set overlay, `merge_*` | 450 |
| `facets.rs` | The transaction's facet and bitmap-scan entry points around the algebra | 230 |
| `ordered.rs` | The transaction's ordered-index reads over the LSM index trees; `OrderedIx::of_table` | 290 |
| `handover.rs` | `SyncBuild`, the handover state machine | 260 |
| `build.rs` | The online ordered-index build | not capped (580 today) |

The caps sum to 1 550. Call sites elsewhere (DDL, recovery, the checkpoint capture, the
commit path's ordered-index writes, accessors, the `RowSource` adapter) contain no index
logic, which criterion 3's `grep` checks. A file over its cap is reported, with the reason,
before the phase closes.

### `EngineInner` grouping (criterion 7)

One commit per group, each changing only the struct, its constructor in `open.rs` and field
paths (`self.x` → `self.group.x`); smallest blast radius first. The field count is re-taken
after 29a (48 before it).

| Group | Fields |
| --- | --- |
| `hooks: Hooks` (the whole field is `testing`-gated) | `checkpoint_hook`, `capture_probe`, `backup_hook`, `build_hook`, `create_index_hook` |
| `builds: IndexBuilds` | `builds`, `build_failures` |
| `tasks: Tasks` | `executor`, `weak`, `background`, `tasks`, `storage_tasks`, `_clock_wake` |
| `checkpoint: Checkpoints` | `checkpoint_run`, `manifest`, `checkpoint_wal_mark`, `capture_steps` |
| `snapshots: Snapshots` | `registry`, `conflict_horizon`, `version_horizon`, `gc`, `retention`, `next_txn_id` |
| `reps: Representations` | `indexes`, `index_stats`, `sync_stats`, `maintenance` |
| `commit: CommitPipeline` | `commit` (renamed `section`), `leader`, `wal_spare`, `visible_ts`, `assigned_ts`, `durable_ts`, `lowest_pending_sync`, `priority_gate`, `maintenance_waiting`, `wal_appended`, `anatomy`, `commit_times` |
| top level (9) | `config`, `vfs`, `locks`, `catalog`, `poisoned`, `close`, `lsm_env`, `recovery`, `dir_lock` |

Note of 2026-11-29 (review of item 8, F1; row 126): as built, `Hooks` has seven members. The
two `testing`-gated probes `checkpoint_step_probe` and `index_read_probe` were added on
2026-11-27, after this table was written, and are grouped with the hooks, so the top level
stays at nine fields; `EngineInner` had 50 fields before the grouping, not 48.

**Drop order.** `dir_lock` stays the last field of `EngineInner` (the directory lock is
released after everything else, ADR-0038 and ADR-0039). Top-level fields keep their relative
positions; each group is inserted at the position of its first field today; fields inside a
group keep the relative order they have in the struct today (the table's order within a row
is not normative). That moves fields earlier in the drop sequence, including but not limited
to `storage_tasks`, `_clock_wake`, `wal_appended`, the hooks, `wal_spare` and `leader` (which
share the WAL's state with `commit` and today drop after `manifest` and `vfs`) and `registry`,
`gc` and `retention` (today after `catalog` and `locks`): the implementer reads every
`Drop` impl of the types involved and `Engine`'s explicit drop sequence, the log records for
each moved field why its position does not matter, and a field whose position does matter
stays at the top level. Where code destructures or borrows several fields at once, the borrow
is of the group's field paths, not of the group as a whole. Phase 30b builds its maintenance
driver on `tasks`.

### Latency report (criterion 9)

The "before" binary (the commit before B1) and the "after" binary (the last commit) are both
built for release without `testing` and run back to back at the phase close, on the session
host with nothing else running: `commit-disk` and `latency` at their smoke scales, five runs
each, interleaved. The log reports minimum, median and maximum of each. Not a gate (P3 has no
performance gate); a median difference above the runs' own spread is investigated (the
`#[inline]` list) and the result recorded either way.

## Test plan

| Criterion | Check |
| --- | --- |
| 1, 2 | The dependency lint; the files are gone from `rizzdb-txn` |
| 3 | The residue table in the log, per block, from `count-lines.sh` |
| 4 | Each cut's pins before its push; `check-move.py` on B2 and every move; at each batch gate the full checks, the differentials also in `--release`, the loom command (43, warning-free), the crash campaign |
| 5 | The diff of `crates/rizzdb-query` and `crates/rizzdb-bench` over the phase is empty or listed in the log with the reason |
| 6 | `cargo test -p rizzdb-index` runs the decode-rule tests (count in the log) |
| 7 | The suite; `EngineInner` has 9 top-level fields and 7 groups (6 without `testing`), `dir_lock` last |
| 8 | `as_any_mut` is not in `crates/` |
| 9 | The two sets of figures in the log |

## Open questions

None.

## Work items

Status: `Pending` → `Implemented` → `Reviewed`. Trailer `Work-Item: phase-29c/<#>`. "Moved"
counts production lines that change file or crate; "prod" is net production lines added.

| # | Item | Acceptance criteria | Est. moved / prod / test | Depends on | Status | Commits |
| --- | --- | --- | --- | --- | --- | --- |
| 1 | The "before" binary; B1 with its new tests; B2; B3 | Criterion 4 for these cuts | 120 / +40 / +80 | ADR-0041 accepted | Reviewed | `9459af1`, `9d8b863`, `37193cb`, `3bb2325`; review fixes `28b58bf`, `a51cf95`, `b3d24d3` |
| 2 | B4–B9, B11 | Criterion 4; criterion 8 (B8) | 150 (in crate) / +200 / +60 | 1 | Reviewed | `4484504`, `b7ff2df`, `5bd1870`, `cbe3cab`, `044d56c`, `e8a4037`, `c54438a`, `13c6c99`, `9c6701b`; review fixes `1d27861`, `163e590`, `a37b3e9` |
| 3 | B10, B13 (two commits), B14, B15 | Criterion 4 | 450 (in crate) / +120 / +40 | 2 | Reviewed | `4811eee`, `d49add0`, `78154b6`, `bc995b8`, `415914d`, `e02ef21`; review fixes `5c5fd61`, `9821145`, `94e96d7` |
| 4 | B16, B17, B18 | The no-feature builds; the loom command | 0 / +150 / 400 changed | 3 | Reviewed | `6c904b4`, `f8d633d`, `acd330d`; review fixes `8a76169` |
| 5 | `rizzdb-base`: two move commits; the dependency lint | Criterion 1 | 770 / +40 / 0 | 4 | Reviewed | `042f673`, `96b6779`, `c6efb74`, `c58d94a`, `c242ddd`, `ba829e8`, `472a290`, `186dce6`, `e2cd671`; review fixes `ed722e2`, `c9c7338`, `09d2acf`, `51c83d7`, `eec1c8b` |
| 6 | `rizzdb-index`: I1, I2 | Criterion 2 in part (criterion 6 at item 7: the decode tests move with the writer, row 122) | 2 300 / +40 / 1 000 moved | 5 | Reviewed | `bfd85ea`, `48b76fe`, `8e5dd87`, `1f56176` (I1), `c85ce84`, `3f9a541`, `9a3be24`, `aaa4e69`, `8252a32`, `5c2536f` (I2), `5bb7632`, `8253825`, `a54168f`, `f8eb521`; review fixes (in item 7) `8da9065`, `adacf76`, `62d574f`, `544e5a5`, `35ab671`, `9933c0f` |
| 7 | `rizzdb-index`: I3 (with the loom command), I4; the closing commit; ADR amendments; the latency report | Criteria 2, 3, 5, 9 | 2 150 / +60 / 800 moved | 6 | Reviewed | `bd3f1d8`, `fa46e98`, `dd50537`, `8ca98ed`, `6455a08`, `bb59d19`, `40ac2b9`, `a93268a` (I3), `ebd48e7`, `e48b7b3`, `544e5a5`, `35ab671`, `58731b7`, `da9197a`, `9ba3834` (I4), `bffc2b2`, `9933c0f` (closing); review fixes `58b2cb1`, `27359d8`, `3242bfe`, `831610a`, `97be2c8`, `7e78e95`, `37de342`, `20a631b`, `6f7f048`, `b34774e` |
| 8 | `EngineInner` grouping, seven commits | Criterion 7 | 0 / +60 / 0 | 7 | Reviewed | `606f771`, `719da1b`, `ddd2b54`, `93a195e`, `aec000b`, `7d989ff`, `01929ae` |

**Totals, reconciled with ADR-0041:** about 5 200 production lines change crate (770 to the
foundation, 4 450 to the index crate); about +700 production lines are added by this phase.
With 29b's about +800 and 29a's measured reduction, the log states the expected total against
the P3 baseline (57 373) before item 1 starts; **if the expectation is above the baseline,
the coordinator stops before item 1 and asks the user**, because P3's criterion "the
production line count goes down" would be missed by the extraction the user chose, and only
the user can accept that.

Review batches: item 1 at `ultra` (commit-section state, the synchronous apply path); item 2
at `ultra` (keep sets decide which old versions stay visible; the prune install; recovery's
settle and load); items 3–4 at `ultra` (facet and bitmap reads implement snapshot equivalence
with the write-set overlay) with the differentials in debug and release; item 5 at `ultra`
(the commit-section flag changes crate) with `check-move.py`; item 6 at `ultra` (the
publication protocol changes crate) with `check-move.py` and loom; item 7 at `ultra` (the
index file reader is a format trust boundary and loading is recovery, moved unchanged; the
reviewer confirms with the script); item 8 at `high`. Five of these are single-item batches,
where the process asks for two to four related items: each is a distinct trust boundary
whose review should not be diluted, and the items are already groups of several cuts or
moves. Each batch's done gate is one run of the full checks with `--no-fail-fast`.

## Cut rules

No item is cut by the coordinator (exit criterion 3 and row 87). The phase moves more than
the process's size for one phase but adds about 700 production lines; it stays one phase
because the cuts and the moves are one design under one ADR, reviewed in seven batches. Item 8
does not depend on ADR-0041 and may close after the rest. Stop rules for the coordinator:

- A cut whose pin fails, or that needs a run-time difference this spec does not name, stops;
  the coordinator narrows it here (a logged contract change) or asks the user.
- If B13 cannot keep its differentials green in every configuration, or B8 cannot keep the
  orders above, that code stays in `rizzdb-txn` for this phase **only after asking the user**
  (it narrows row 87).
- A move commit that `check-move.py` rejects is not pushed.

## Outcome and retro

Closed on 2026-11-29 (decision-log row 127). **Every claim rests on local checks only**
(GitHub Actions still refuses jobs for billing).

| Criterion | Verdict | Verified by |
| --- | --- | --- |
| 1 `rizzdb-base` exists | Met | Moves `ba829e8`, `472a290` (MOVE, EQUAL with MIR inlining off); the dependency lint; review of items 4–5 |
| 2 `rizzdb-index` exists, names no engine type, no `rizzdb-lsm` | Met | Moves I1–I4 (`1f56176`, `5c2536f`, `a93268a`, `9ba3834`), each MOVE and EQUAL; the dependency lint (79 edges); reviews of items 6 and 7, which planted edges and saw them flagged |
| 3 The residue is the closed list, within its caps | Met | `index/maintain.rs` 279 of 320, `index/read.rs` 413 of 450, `facets.rs` 203 of 230, `ordered.rs` 284 of 290 (its `testing`-gated probe is a support file, row 126), `handover.rs` within 260: under 1 420 of 1 550; the `grep` finds `index/maintain.rs` only |
| 4 No behaviour change beyond the named cuts | Met | The final gate (log, "Phase close"); every move commit passes `check-move.py`; seven independent reviews reverted or mutated each cut against its pins |
| 5 The engine's public API is unchanged | Met | `git diff 79c9479 HEAD -- crates/rizzdb-query crates/rizzdb-bench` is empty; two methods that had become public were narrowed in the review of item 7 (F1) |
| 6 The index crate tests its own file format | Met | `cargo test -p rizzdb-index`: 34 tests, 20 of them the decode-rule tests (moved at I3, row 122) |
| 7 `EngineInner`'s fields are grouped | Met | 9 top-level fields and 7 groups (6 without `testing`), `dir_lock` last; review of item 8 by a path-normalised diff. `Hooks` has seven members, not five (row 126) |
| 8 `SyncWriter::as_any_mut` is gone | Met | `grep -rn as_any_mut crates/` is empty |
| 9 Commit latency is reported before and after | **Met as a report; one figure not resolved** | Log: runs A–D and, on the final commit, E and F. No median outside its run's spread; the apply cost per mutation is above "before" in seven of eight runs (+2 to +16 %) |

**What differed from the design.**

- **The line count rose, as the user accepted (row 116):** production 58 422 → 58 979
  (+557; the spec estimated about +700). `rizzdb-txn` went from 21 289 to 16 124 production
  lines; `rizzdb-base` holds 804 and `rizzdb-index` 4 918.
- **Two moves were not equal as built, for reasons outside the moved code.** `check-mir`
  read a closure inside a closure of another crate as a changed path (fixed in the tool with
  self-tests, row 122); rustc prints a dependency's types differently once no library code of
  the crate names it (a named use kept across the move, row 123). No verdict was waived.
- **Criterion 6 was verified at item 7, not item 6:** the decode tests need the writer, which
  moved at I3 (row 122).
- **Twelve `#[inline]` attributes were added after the moves** (row 125), after four runs
  with the reference `commit()` p50 above "before". Item 8 and the review fixes came after
  that measurement, so the protocol was run again on the final commit.
- **The spec's lists of what is `pub` in `rizzdb-index` were wrong in both directions**
  (row 126): 29 items were wider than any user, and two constructors listed as test-only are
  called by recovery.
- **Three tests were defective, none through 29c:** a fixed index id (row 122), a sim-clock
  wait that could hang (rows 125, 126), and two device-halting suites with a 60 s stall
  timeout (row 126 (d): 5 of 240 runs took minutes).

**Retro.**

- **Did CI run?** No.
- **Did any required review not happen?** No. Items 1–7 at `ultra`, item 8 at `high`, each
  by a fresh agent in its own clone. No review found a behaviour change in a move. The major
  findings were two lint evasions (items 4–5) and, in items 1–3, tests that did not pin their
  cut.
- **Estimates against actuals.** Production +557 against about +700. Item 7 moved about
  2 800 lines against 2 150 estimated. The phase took 122 commits.
- **Suggestion box:** 27 entries from this phase; see the phase-close report.
- **Not resolved, carried as a suggestion for P4:** the apply cost per mutation after the
  moves, and whether the release profile should use LTO.
