# Phase 29b — Crate boundaries: moves and splits

- **Status:** Draft
- **Log:** `docs/specs/logs/phase-29b-log.md`
- **Plan section:** [P3 plan, Phase 29](../p3-plan.md#phase-29--deletion-and-crate-boundaries)
  (29a deletion; 29b moves and splits; 29c the foundation and index crates, rows 82 and 90)
- **ADRs:** amends 0035 (decision 3 names `nexdb-column`); no new ADR
- **References:** none studied; the phase moves existing code and designs no mechanism.
- **Depends on:** Phase 29a closed (the `testing` feature, retired traits, `ManifestV2`).
- **Gate for every claim:** local checks only, until GitHub Actions starts jobs (row 81).

## Goal and exit criteria

Move code to where it belongs without changing what it does. Every move is its own commit and
is checked mechanically; the few changes that are not moves are separate, small and named
here.

1. **`nexdb-column` is gone:** its modules are `nexdb_lsm::memtable`.
2. **The column scan lives in `nexdb-lsm`** (`nexdb_lsm::colscan`), with no dependency on a
   transaction type.
3. **The query AST lives in `nexdb-query`;** `nexdb-core` has no `query` module.
4. **Four files are split by ownership:** `nexdb-txn/src/index.rs` and `lsm.rs`,
   `nexdb-lsm/src/run.rs`, `nexdb-log/src/manifest.rs`.
5. **The probe lint is replaced by visibility:** `Table`'s probe object is private to
   `table.rs`; the awk rule and its fixture are deleted.
6. **Every move commit passes `scripts/check-move.sh`**, and the suite, the loom models and
   the crash campaign pass unchanged at each batch's gate.

## Scope

In: the above. Out:

- `nexdb-base`, `nexdb-index`, `SyncWriter::as_any_mut`, the grouping of `EngineInner`'s
  fields: Phase 29c (the grouping is a rename across about 25 files and runs last, on the
  final layout).
- The slot and dispatch lints: not replaceable by visibility (`Row::values` is public in
  `nexdb-core`; Rust has no private enum variants). They stay.
- Any behaviour change. The four non-move changes are listed under "Cuts".

## Design

### Move discipline

- **A move commit** contains only: `git mv`; the `mod`, `use` and `pub use` lines the move
  needs; path rewrites (`crate::` ↔ `super::` ↔ `nexdb_x::`); visibility keywords; `Cargo.toml`
  entries; documentation paths. It may exceed 500 lines.
- **`scripts/check-move.sh REV`** fails unless, for the commit, the multiset of removed
  source lines equals the multiset of added source lines after dropping blank lines and lines
  that are `use`/`mod`/`pub use` declarations, and after normalizing a fixed list of rewrites
  given on the command line (`--rewrite 'crate::=super::'` and the like) and visibility
  keywords. It prints every line that differs. It has a fixture test (a scratch repository
  with one pure move and one move that changes a literal). The coordinator runs it on each
  move commit and pastes its output into the log; the reviewer re-runs it.
- **A split commit** (one file into a module directory) is a move in which lines stay in the
  same crate. The rule for all four splits: a struct whose `impl` blocks are split keeps its
  definition in the parent module and its `impl` blocks go to child modules, which see the
  parent's private fields, so **no field visibility changes**; an item used by a sibling
  module gets `pub(super)`. Test files keep names ending in `tests.rs` (the lints exempt by
  name), and every test path named in `.config/nextest.toml` stays valid.
- Anything that is not a move is a **cut**: its own commit before the move it enables, small,
  with the test that pins it named below.

### M1 — `nexdb-column` → `nexdb_lsm::memtable`

- `crates/nexdb-lsm/src/memtable/{mod.rs, delta.rs, log.rs, runs.rs, schema.rs, sync.rs,
  view.rs}`; `mod.rs` is the old `lib.rs` with its re-exports unchanged; declared
  `pub mod memtable`, not re-exported at the crate root.
- Commit 1, the move: 15 `crate::` paths become `super::`; the 13 import sites in `nexdb-lsm`
  and `nexdb-txn` change path (`EngineConfig.run_merge_policy`'s type path becomes
  `nexdb_lsm::memtable::RunMergePolicy`); `nexdb-column` leaves the workspace dependencies and
  both `Cargo.toml`s; the directory is deleted; the README's crate table; ADR 0035 gets a
  dated amendment (its decision 3 says what "stays in `nexdb-column`").
- Commit 2: the 55 `pub(crate)` items of the moved files become `pub(super)`, so the fold does
  not widen them to all of `nexdb-lsm` (compile-checked; no logic).
- Commit 3: `delta.rs`'s `oracle` module (`DeltaStore`, the P0 delta store, a test oracle of
  222 lines) goes behind `nexdb-lsm/testing`; 29a's criterion 4 missed it.
- The loom command loses `-p nexdb-column` (`AGENTS.md`, `ci.yml`); the count stays 43.
  `log.rs` sizes its pages with `cfg!(any(test, loom))`, which is now also true in
  `nexdb-lsm`'s unit-test build: no such test builds a `DeltaWriter` today; the log records it.

### M6 — file splits

| File | New files | What each owns |
| --- | --- | --- |
| `nexdb-lsm/src/run.rs` | `run/format.rs` (constants, `Tree`, `Origin`, `RunValue`, encode and decode helpers, `RunProps`, `Footer`); `run/writer.rs` (`Put`, `RunOptions`, `RunWriter`); `run/block.rs` (`Block`, `Values`, `LazyCell`); `run/handle.rs` (`Index`, `Seek`, `Retire`, `RunHandle` open and properties, its `Drop`); `run/fetch.rs` (the read `impl RunHandle` blocks, `Touched`, `FetchSearch`, the gated counters); `run/cursor.rs` (`EntryRef`, `EntryValue`, `RunCursor`) | The on-disk vocabulary; the one job writing a file; the decoded unit the block cache owns; the open file and retire-on-drop; reads through the cache; one reader's iteration state |
| `nexdb-log/src/manifest.rs` | `manifest.rs` (magic, names, `ManifestV2`, `ManifestDecode`, `newest_valid_manifest`); `manifest/entries.rs` (the entry types and `check_*`); `manifest/wire.rs` (`seal`, `check_crc`, `decode_v8`, frame functions, every `put_*`/`get_*`); `manifest/component_edit.rs` (`ComponentEdit`, `LsmTreeKind`, `apply_level_edit`) | The manifest as a value; the entry model and its invariants; the byte layout (the trust boundary); what a checkpoint install changes |
| `nexdb-txn/src/lsm.rs` | `lsm/config.rs`; `lsm/env.rs`; `lsm/retained.rs`; `lsm/memtable.rs` (`MemWriter`, `MemRoot`, `Frozen`, `LsmRoot`, freeze and memtable merge); `lsm/apply.rs` (`impl ApplySink`); `lsm/read.rs` (`impl TableReader`, `LsmRowScan`, `impl ChunkSource`); `lsm/flush.rs`; `lsm/compact.rs`; `lsm/durable.rs` (`impl DurableComponent`, installs, retire); `lsm/index_trees.rs`; `lsm/probe.rs` (`impl TableProbe`, statistics, hook setters). `struct LsmAuthority` stays in `lsm.rs` | The embedder's configuration; the per-engine environment; GC accounting; the `writer` mutex and published roots; the commit section's write path; lock-free readers; the `flush` mutex; the per-tree compaction mutexes; the `durability` mutex and the manifest; ordered-index trees; inspection |
| `nexdb-txn/src/index.rs` | `index/root.rs` (`PositionRoot`, `IndexRoot`, `position_mut`); `index/codes.rs` (`ValueCodes`, `LatestValues`); `index/shared.rs` (`IndexShared`, `IndexStats`, `Indexes`, `impl HasLower`); `index/writer.rs` (`IndexWriter`, apply, replay, settle, `LoadedIndexWriter`, `impl SyncWriter`); `index/writer/prune.rs` (keep sets, `PruneCursor`, `select_batch`, `install_prune`); `index/maintain.rs` (`IndexBuild`, the `impl EngineInner` block); `index/read.rs` (the `impl Txn` block, `merge_*`); `index/check.rs` (the gated image and rule checks); `index/tests.rs`, `index/loom_tests.rs` | Published data readers own; the writer's private tables; state shared by readers, the task and the writer; the single writer under the commit mutex; the prune install; engine glue; a transaction's read path; test support |

Each split is one commit (the `index.rs` split may be two: production, then the test modules)
and is checked by `check-move.sh`. The `index.rs` split is what Phase 29c's moves start from.

### M2 — the column scan → `nexdb_lsm::colscan`

The scan (`lsm/colscan.rs`, `colscan/merge_all.rs`) has no transaction dependency, but it
names five engine-side items. Each is cut in place first; `colscan_tests.rs` stays in
`nexdb-txn` (it tests `LsmAuthority` through a fixture).

| Cut | Change | Logic-free? | Pinned by |
| --- | --- | --- | --- |
| C1 | `scan_stats.rs` moves whole to `nexdb_lsm::scan_stats` (it uses std only); `nexdb-txn` re-exports `ScanStats` and `capture_scan_stats`; `ScanCounters` becomes `pub` | A move | `check-move.sh`; the scan-statistics tests of `tests/column_scan.rs` |
| C2 | The scan takes `ColumnScanInput { mems: Vec<DeltaRoot>, rows: Levels, hold: Box<dyn Any + Send + Sync> }` instead of `Arc<LsmRoot>`; a method on `LsmRoot` builds it. `mems` is the active memtable, then the frozen ones newest first, as the scan reads them today; `hold` keeps the root alive exactly as the scan's `_root` field does | Yes: the scan already clones each `DeltaRoot` and run handle; the root is held for the same lifetime | `scan_equals_merge_all`, `column_engine_matches_model_on_3k_histories`, `tests/column_scan.rs`, `tests/column_tables.rs` |
| C3 | `impl ChunkedRead for LsmColumnScan` and `MergeAllScan` become an inherent `next_chunk(&mut self, max) -> Result<ScanChunk>` with `ScanChunk { batch, examined_through, more }`; a 30-line adapter `ColumnRead<S>` in `nexdb-txn` implements `ChunkedRead` by wrapping the batch in `Fetched::Columns`. `ChunkedRead` stays the engine's table-read contract. The `max == 0` check keeps a private copy in the scan | Yes: one more non-virtual call per chunk | The same tests; `cold_column_table_fits_the_cache_at_encoded_size` |
| C4 | Private copies of `type Handle` and `row_id` in the scan; `MERGE_ALL` and its two functions move to `lsm.rs` (consulted only at the call site; gated by 29a); `LsmColumnScan`, `MergeAllScan`, `ColumnScanStats` become `pub` with doc comments | Yes | Compile; the no-feature clippy |
| C5 | The move: `crates/nexdb-lsm/src/colscan.rs` and `colscan/merge_all.rs` (the latter under `feature = "testing"`); `scripts/count-lines.sh`'s support list follows `merge_all.rs` in the same commit | A move | `check-move.sh` |

If `LsmRoot` is not `Send + Sync` under loom (unverified by the study), `hold` uses the bound
that `Arc<LsmRoot>` satisfies today and the log records it; the scan's `Send`-ness must not
change (a compile-time assertion is added before C2).

### M4 — the query AST → `nexdb-query`

`nexdb_core::query` holds the AST and binder (about 630 production lines), the result
containers and four `From` impls for `Value`. The reference model evaluates bound queries, and
every crate's tests use the model, so the move needs the test dependencies untangled first.

| Step | Change |
| --- | --- |
| Q1 | A new crate `tests/seed` (`nexdb-seed`) holds `seed.rs` (98 lines). Unit tests under `crates/*/src` use `nexdb_seed` (about 70 sites); `nexdb-core` and `nexdb-lsm` drop their `nexdb-model` dev-dependency; the model re-exports `seed`, so integration tests do not change. This also removes today's core ↔ model test cycle |
| Q2 | Inside `nexdb-core`: the `From<…> for Value` impls move to `value.rs` (the orphan rule keeps them in core); `AccessPath` moves beside `Error` (so `Error::AccessPathUnavailable` is unchanged); `ResultSet`, `RowView`, `Rows` become `result.rs` beside `ResultBatch`; the tail of a `schema.rs` test that binds a query moves in Q4 |
| Q3 | `nexdb-txn` and `nexdb-log` take the model as `[target.'cfg(not(loom))'.dev-dependencies]`, so the loom build never compiles the plain engine as the model's dependency; `check-disallowed.sh` gains a rule with a fixture: `nexdb_model` is not named under `crates/*/src` outside `nexdb-bench` (a unit test that used the model's query types would see two instances of `nexdb-query`) |
| Q4 | The move: `CmpOp`, `Expr`, `col`, `lit`, `AggFunc`, `Agg` and its builders, `Order`, `Query`, `BoundExpr`, `BoundAgg`, `BoundQuery` and their tests go to `nexdb-query/src/ast.rs`, re-exported at the crate root; `nexdb-query` re-exports `AccessPath` and the result types |
| Q5 | The 47 import sites change (`nexdb-bench` 16, `nexdb-query` 26, the model 4, `nexdb-txn/tests/common` 1) and `nexdb-model` gains a normal dependency on `nexdb-query`; the crate doctest's imports |

Consequence, stated: `cargo test -p nexdb-log` now compiles the engine, because the model
depends on the query crate. Accepted; the fast profile's duration before and after is logged.

### Probe lint → visibility

`Table.probe` becomes private to `table.rs`; `Table` gets named delegates for the seven
marked uses (`key_count`, `version_count`, `changed_after`, `key_changed_after`, `lsm`, and,
gated, `sink_calls`, `latest`). The awk probe rule, its fixture and the `// probe:` markers
are deleted in the same commit.

## Test plan

| Criterion | Check |
| --- | --- |
| 1–4 | `check-move.sh` on every move and split commit (output in the log); the identifiers `nexdb_column`, `nexdb_core::query` are gone from `crates/` and `tests/`; the suite passes with no test deleted |
| 2 | The differentials named in the cuts, in the default, tiny and column configurations; the `Send` assertion |
| 3 | The loom command builds (the `cfg(not(loom))` dev-dependency works); the new lint fixture |
| 5 | `check-disallowed.sh` no longer has a probe rule; a scratch edit that names `table.probe` outside `table.rs` fails to compile (recorded) |
| 6 | Full checks and the crash campaign at each batch's gate; `count-lines.sh` after each item |

## Open questions

None.

## Work items

Status: `Pending` → `Implemented` → `Reviewed`. Trailer `Work-Item: phase-29b/<#>`.
"Moved" lines are not production changes; "prod" is net production lines added.

| # | Item | Acceptance criteria | Est. moved / prod / test | Depends on | Status | Commits |
| --- | --- | --- | --- | --- | --- | --- |
| 1 | `scripts/check-move.sh` and its fixture test | It passes a pure move and fails a move with a changed literal | 0 / 120 (shell) / 40 | — | Pending | |
| 2 | M1: `nexdb-column` → `nexdb_lsm::memtable`; visibility; `oracle` gated; ADR 0035 | Criterion 1 | 2 300 / 0 / 0 | 1 | Pending | |
| 3 | Splits of `run.rs` and `manifest.rs` | Criterion 4 | 4 900 / +30 / 0 | 1 | Pending | |
| 4 | Split of `lsm.rs` | Criterion 4 | 4 100 / +40 / 0 | 1 | Pending | |
| 5 | M2: cuts C1–C4, move C5 | Criterion 2 | 2 400 / +60 / +10 | 2, 4 | Pending | |
| 6 | Split of `index.rs` | Criterion 4 | 5 750 / +40 / 0 | 1 | Pending | |
| 7 | M4: Q1–Q5 | Criterion 3 | 900 / +30 / +20 | 1 | Pending | |
| 8 | Probe lint → visibility | Criterion 5 | 0 / +20 / −60 (fixture, rule) | 4 | Pending | |

Review batches, each at `high` with `check-move.sh` re-run by the reviewer: items 1–3 (the
splits of `run.rs` and `manifest.rs` move format code without changing a byte of it; the
reviewer confirms that with the script, which is why `high` suffices and the log says so);
items 4–5; items 6–7; item 8 with the phase close. Each batch's done gate is one run of the
full checks, with `--no-fail-fast`, on the commit that holds the batch and its fixes.

## Cut rules

No item is cut by the coordinator (exit criterion 3). A move commit that `check-move.sh`
rejects is not pushed: either the difference is a rewrite the script should know (added to its
command line and logged) or the commit is not a move and is split into a cut and a move. If a
cut turns out to need a behaviour change this spec does not name, the item stops and the
coordinator narrows it here (a logged contract change) or asks the user.

## Outcome and retro

Filled in at phase close.
