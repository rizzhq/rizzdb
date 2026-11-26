# Phase 29b — Crate boundaries: moves and splits

- **Status:** Draft (round 2)
- **Log:** `docs/specs/logs/phase-29b-log.md`
- **Plan section:** [P3 plan, Phase 29](../p3-plan.md#phase-29--deletion-and-crate-boundaries)
  (29a deletion; 29b moves and splits; 29c the foundation and index crates, rows 82 and 90)
- **ADRs:** amends 0035 (decision 3 names `nexdb-column` and its test oracle) and 0024
  (decision 1's `// probe:` lint); no new ADR. ADR bodies cite symbols, so the splits amend
  none; an ADR found citing a split file by path gets a dated note in the split's commit.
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
6. **Every move commit passes `scripts/check-move.py`**, and the suite, the loom models and
   the crash campaign pass unchanged at each batch's gate.

P3's criterion "the production line count goes down" is judged at the end of Phase 29 (the
close of 29c), not here: splits add import blocks (see the estimates).

## Scope

In: the above. Out:

- `nexdb-base`, `nexdb-index`, `SyncWriter::as_any_mut`, the grouping of `EngineInner`'s
  fields: Phase 29c.
- The slot and dispatch lints: not replaceable by visibility (`Row::values` is public in
  `nexdb-core`; Rust has no private enum variants). They stay.
- Any behaviour change. The non-move changes are listed as cuts.

## Design

### Move discipline

A **move commit** contains only: `git mv` or the re-homing of whole items; `mod`, `use` and
`pub use` lines; path-prefix rewrites; visibility keywords; `Cargo.toml` entries;
documentation paths; and what rustfmt does to the moved text. It may exceed 500 lines. A
moved test file takes its `proptest-regressions` file with it.

**`scripts/check-move.py REV`** (Python; linted by `check-scripts.sh`) decides whether a
commit is a move. A multiset of lines is not enough: it rejects every split (a divided `impl`
block, a de-indented inline module, rustfmt's re-wrapping) and accepts real changes (reordered
match arms, a swapped `use`, a widened `pub`). The rules:

| Rule | What it checks |
| --- | --- |
| Tokens, not lines | Each top-level item is compared as a whitespace-free token stream, with a `,` before `)`, `]` or `}` removed, so rustfmt's re-wrapping and de-indentation pass |
| Order-preserving | Each destination file's item sequence is an order-preserving image of the source: contiguous blocks that start at a top-level item (or at a method, when an `impl` block is divided). The script prints the **block map** (source range → destination file); the reviewer reads the map, not the lines |
| Divided `impl` blocks | Allowed additions are exactly: a repeated `impl` header with identical generics, where-clause and attributes, and its closing brace; `//!` module doc lines; `mod` lines. Each is printed |
| Imports | `use` lines are not ignored: every path a destination file imports must, after the declared prefix rewrites, be in the source file's import set (multi-line `use {…}` handled). Anything else fails: `crate::sync::Arc` against `std::sync::Arc` is the case that would silently remove loom coverage |
| Visibility | Every changed visibility keyword is printed. The ceiling is `pub(super)` in a split and `pub(crate)` in a move; a wider one passes only for names given as `--allow-pub NAME` |
| Module attributes | The attributes of each new `mod` line equal those of the inline module or declaration it replaces (`#[cfg(feature = "testing")]`, `#[cfg(all(test, loom))]`) |
| Rewrites | Only path prefixes ending in `::`, given as `--rewrite OLD=NEW` and recorded in the commit's `Move-Rewrites:` trailer; the reviewer runs exactly those |
| Comments | Compared too; only the declared path rewrites may differ |
| Other files | The full diff of non-`.rs` files is printed for reading |

Fixtures (a scratch repository built by the script's own test): must pass — a pure move, a
split with a divided `impl`, an inline test module turned into a file, a rustfmt-reflowed
line; must fail — a changed literal, swapped match arms, an attribute moved to a neighbouring
item, a widened `pub`, a swapped `use`, a `cfg` dropped from a `mod` line, a statement moved
between bodies. The coordinator runs the script on each move commit and pastes its block map
into the log; the reviewer re-runs it.

**Split rule.** For each struct whose `impl` blocks are divided, the implementer chooses, and
the log lists the choice:

- the definition stays in the parent module and the `impl` blocks go to children (children see
  the parent's private fields; no field visibility changes); or
- the definition goes to a child with its main `impl`, and only the fields that sibling
  modules or the module's tests read get `pub(super)` (the script lists them).

The parent keeps private `use child::*` globs, so tests with `use super::*` and existing
sibling imports (`manifest/edit.rs` imports 18 private items of `manifest.rs`) still resolve.
Test files keep names ending in `tests.rs`; every path in `.config/nextest.toml` stays valid;
`scripts/count-lines.sh` gains each new test file in the commit that creates it.

Anything that is not a move is a **cut**: its own commit before the move it enables, small,
with its pin named below.

### M1 — `nexdb-column` → `nexdb_lsm::memtable`

- `crates/nexdb-lsm/src/memtable/{mod.rs, delta.rs, log.rs, runs.rs, schema.rs, sync.rs,
  view.rs}`; `mod.rs` is the old `lib.rs` with its re-exports; `pub mod memtable`, not
  re-exported at the crate root.
- Commit 1, the move: `crate::` paths (19, two of them intra-doc links) become `super::`; the
  13 import sites change path (`EngineConfig.run_merge_policy`'s type is then
  `nexdb_lsm::memtable::RunMergePolicy`); `nexdb-column` leaves the workspace; the README's
  crate table; ADR 0035's dated amendment.
- Commit 2: the moved files' `pub(crate)` items (53) become `pub(super)`, so the fold does not
  widen them to all of `nexdb-lsm`.
- Commit 3: `delta.rs`'s `oracle` module (the P0 delta store, a test oracle; users: `view.rs`'s
  tests and `nexdb-txn`'s `loom_read_guard`) goes behind `nexdb-lsm/testing` (29a's criterion
  4 missed it). In `count-lines.sh` the file **stays in the production class**, so the gate
  buys no line-count reduction.
- The loom command loses `-p nexdb-column` (`AGENTS.md`, `ci.yml`); the count stays 43.
  `log.rs` sizes its pages with `cfg!(any(test, loom))`, now also true in `nexdb-lsm`'s
  unit-test build; no such test builds a `DeltaWriter` today (recorded).

### M6 — file splits

| File | New files | What each owns |
| --- | --- | --- |
| `nexdb-lsm/src/run.rs` | `run/format.rs` (constants, `Tree`, `Origin`, `RunValue`, encode and decode helpers, `RunProps`, `Footer`); `run/writer.rs` (`Put`, `RunOptions`, `RunWriter`); `run/block.rs` (`Block`, `Values`, `LazyCell`); `run/handle.rs` (`Index`, `Seek`, `Retire`, `RunHandle` open and properties, its `Drop`); `run/fetch.rs` (the read methods of `RunHandle`, `Touched`, `FetchSearch`, the gated counters); `run/cursor.rs` (`EntryRef`, `EntryValue`, `RunCursor`) | The on-disk vocabulary; the one job writing a file; the decoded unit the block cache owns; the open file and retire-on-drop; reads through the cache; one reader's iteration state |
| `nexdb-log/src/manifest.rs` | `manifest.rs` (magic, names, `ManifestV2`, `ManifestDecode`, `newest_valid_manifest`); `manifest/entries.rs` (the entry types, `check_*`, `ManifestV2::validate`); `manifest/wire.rs` (`seal`, `check_crc`, `decode_v8`, the frame functions, every `put_*`/`get_*`, `ManifestV2`'s `serialize` and `decode_body`); `manifest/component_edit.rs` (`ComponentEdit`, `LsmTreeKind`, `apply_level_edit`) | The manifest as a value; the entry model and its invariants; the byte layout (the trust boundary); what a checkpoint install changes |
| `nexdb-txn/src/lsm.rs` | `lsm/config.rs`; `lsm/env.rs`; `lsm/retained.rs`; `lsm/memtable.rs` (`MemWriter`, `MemRoot`, `Frozen`, `LsmRoot`, freeze and memtable merge); `lsm/apply.rs` (`impl ApplySink`); `lsm/read.rs` (`impl TableReader`, `LsmRowScan`, `impl ChunkSource`, `StorageView`, `SchemaSnapshot`); `lsm/flush.rs` (`FlushState`, `Uninstalled`, `IdleMarks`); `lsm/compact.rs` (`CompactionState`); `lsm/durable.rs` (`Durability`, `Capture`, `impl DurableComponent`, installs, retire); `lsm/index_trees.rs`; `lsm/probe.rs` (`impl TableProbe`, statistics, hook setters). `struct LsmAuthority` stays in `lsm.rs` | The embedder's configuration; the per-engine environment; GC accounting; the `writer` mutex and published roots; the commit section's write path; lock-free readers; the `flush` mutex; the per-tree compaction mutexes; the `durability` mutex and the manifest; ordered-index trees; inspection |
| `nexdb-txn/src/index.rs` | `index/root.rs` (`PositionRoot`, `IndexRoot`, `position_mut`); `index/codes.rs` (`ValueCodes`, `LatestValues`); `index/shared.rs` (`IndexShared`, `IndexStats`, `Indexes`, `impl HasLower`); `index/writer.rs` (`IndexWriter`, apply, replay, settle, `LoadedIndexWriter`, `impl SyncWriter`); `index/writer/prune.rs` (`PruneCursor`, `select_batch`, `install_prune`); `index/keep.rs` (`Keeps`, `RowKeeps`, `row_keeps_bounded`); `index/maintain.rs` (`IndexBuild`, the `impl EngineInner` block); `index/read.rs` (the `impl Txn` block, `merge_*`); `index/check.rs` (the gated image and rule checks); `index/tests.rs`, `index/loom_tests.rs` | Published data readers own; the writer's private tables; state shared by readers, the task and the writer; the single writer under the commit mutex; the prune install; keep sets; engine glue; a transaction's read path; test support |

An item the table does not place goes to the file of the lock or state that owns it, and the
log lists it. **For `index.rs` the second form of the split rule is mandatory** for the types
Phase 29c moves (`IndexWriter`, `LoadedIndexWriter`, `IndexShared`, `IndexRoot`,
`PositionRoot`, `ValueCodes`, `LatestValues`, the prune and keep types): each lives in its
child file with its `impl` blocks, and the fields that `index/check.rs` and `index/tests.rs`
read get `pub(super)`; 29c then moves whole files and replaces those field reads by gated
accessors. Each split is one commit (the `index.rs` split two: production, then the test
modules), checked by the script.

### M2 — the column scan → `nexdb_lsm::colscan`

The scan (`lsm/colscan.rs`, `colscan/merge_all.rs`) has no transaction dependency but names
engine-side items. Each is cut in place first; `colscan_tests.rs` stays in `nexdb-txn` (it
tests `LsmAuthority` through a fixture).

| Cut | Change | Logic-free? | Pinned by |
| --- | --- | --- | --- |
| C1 | `scan_stats.rs` goes to `nexdb_lsm::scan_stats`; `nexdb-txn` re-exports `ScanStats` and `capture_scan_stats`; `ScanCounters` and its `add` and `snapshot` become `pub`; two intra-doc links to engine items are reworded (so this is a cut with a move inside, not a pure move; the script runs with the doc lines printed). `ScanStats` keeps the engine's stream counters it has today | Yes | The script; the scan-statistics tests of `tests/column_scan.rs` |
| C2 | The scan takes `ColumnScanInput { hold: Box<dyn Send>, mems: Vec<DeltaRoot>, version: Arc<Version> }` instead of `Arc<LsmRoot>`; a method on `LsmRoot` builds it. `hold` is the first field, as `_root` is today (it drops before the sources); `mems` is the active memtable, then the frozen ones newest first, as the scan reads them; the scan calls `version.rows()` as today (the root already holds the version in a `std::sync::Arc`, so nothing new is cloned) | Yes | `scan_equals_merge_all`, `column_engine_matches_model_on_3k_histories`, `tests/column_scan.rs`, `tests/column_tables.rs`; a compile-time assertion, added first, that the scan is `Send` |
| C3 | A small trait in the scan's module, `ColumnChunks { fn next_chunk(&mut self, max: usize) -> Result<ScanChunk> }` with `ScanChunk { batch, examined_through, more }`, implemented by `LsmColumnScan` and `MergeAllScan` in place of `ChunkedRead`; one adapter in `nexdb-txn`, `ColumnRead<S: ColumnChunks>`, implements `ChunkedRead` by wrapping the batch in `Fetched::Columns`. `ChunkedRead` stays the engine's table-read contract; the `max == 0` check keeps a private copy in the scan | Yes: one more statically dispatched call per chunk | The same tests; `cold_column_table_fits_the_cache_at_encoded_size` |
| C4 | Private copies of `type Handle` and `row_id` in the scan; `MERGE_ALL` and its two functions go to `lsm/read.rs`, beside the call site; `LsmColumnScan`, `MergeAllScan`, `ColumnScanStats` become `pub` with doc comments | Yes | Compile; the no-feature clippy |
| C5 | The move to `crates/nexdb-lsm/src/colscan.rs` and `colscan/merge_all.rs` (the latter under `feature = "testing"`); `count-lines.sh`'s support list follows `merge_all.rs` in the same commit | A move | The script |

### M4 — the query AST → `nexdb-query`

`nexdb_core::query` holds the AST and binder (about 630 production lines), the result
containers and four `From` impls for `Value`. The reference model evaluates bound queries and
every crate's tests use the model, so the test dependencies are untangled first.

| Step | Change |
| --- | --- |
| Q1 | A new workspace member `tests/seed` (`nexdb-seed`) holds `seed.rs` (98 lines). The 41 unit-test sites under `crates/*/src` and the 8 sites in `nexdb-lsm`'s integration tests use `nexdb_seed`; `nexdb-core` and `nexdb-lsm` drop their `nexdb-model` dev-dependency (for `nexdb-lsm` this is also what lets the loom build stay clear of the engine); the model re-exports `seed`, so every other integration test is unchanged. Today's core ↔ model test cycle goes |
| Q2 | Inside `nexdb-core`: the `From<…> for Value` impls go to `value.rs` (the orphan rule keeps them in core); `AccessPath` goes beside `Error` (so `Error::AccessPathUnavailable` is unchanged); `ResultSet`, `RowView`, `Rows` become `result.rs` beside `ResultBatch` |
| Q3 | `nexdb-txn` takes the model as a `[target.'cfg(not(loom))'.dev-dependencies]` entry: its `loom` is a dev-dependency, so the plain engine must never be compiled under `--cfg loom` as the model's dependency. `check-disallowed.sh` gains a rule with a fixture: `nexdb_model` is not named under `crates/*/src` outside `nexdb-bench` (a unit test using the model's query types would see two instances of `nexdb-query`). Handed to 29c: `nexdb-base` and `nexdb-index` never dev-depend on the model |
| Q4 | The move: `CmpOp`, `Expr`, `col`, `lit`, `AggFunc`, `Agg` and its builders, `Order`, `Query`, `BoundExpr`, `BoundAgg`, `BoundQuery` and their tests go to `nexdb-query/src/ast.rs`, re-exported at the crate root; `nexdb-query` re-exports `AccessPath` and the result types. One `schema.rs` test binds a query through locals of its own: its tail is **rewritten** as a `nexdb-query` unit test (a cut, outside the script, listed in the log) |
| Q5 | The 47 import sites change (`nexdb-bench` 16, `nexdb-query` 26, the model 4, `nexdb-txn/tests/common` 1); `nexdb-model` gains a normal dependency on `nexdb-query` and re-exports the AST, which is how `nexdb-txn`'s integration tests keep naming `Query` without depending on the query crate |

Consequences, stated: `cargo test -p nexdb-log` now compiles the engine (the model depends on
the query crate), and single-crate test builds mix feature settings that no workspace build
has (`nexdb-log` with `testing`, the engine above it without). The full tier therefore gains
`cargo check -p <crate> --all-targets` for `nexdb-log`, `nexdb-txn`, `nexdb-query` and
`nexdb-model`, each alone; `AGENTS.md`, the process document and `ci.yml` change with it. The
fast profile's duration before and after is logged.

### Probe lint → visibility

`Table.probe` becomes private to `table.rs`. `Table` gets named delegates for the six uses in
engine code (`key_count`, `version_count`, `changed_after`, `key_changed_after`, `lsm`, and
the gated `sink_calls`); the read-fault constructor in `testing.rs` that builds a `Table` by
literal becomes a method in `table.rs`. The awk probe rule, its fixture and the `// probe:`
markers are deleted in the same commit, with ADR 0024's dated amendment (its decision 1 says
the lint enforces the marker).

## Test plan

| Criterion | Check |
| --- | --- |
| 1–4 | `check-move.py` on every move and split commit (block maps in the log); `nexdb_column` and `nexdb_core::query` are gone from `crates/` and `tests/`; the suite passes with no test deleted |
| 2 | The differentials named in the cuts, in the default, tiny and column configurations |
| 3 | The loom command builds and runs 43 tests; the new lint fixture; the four single-crate checks |
| 5 | `check-disallowed.sh` has no probe rule |
| 6 | Full checks and the crash campaign at each batch's gate; `count-lines.sh` after each item |

## Open questions

None.

## Work items

Status: `Pending` → `Implemented` → `Reviewed`. Trailer `Work-Item: phase-29b/<#>`. "Moved"
lines are not production changes; "prod" is net production lines added (new files' import
blocks, repeated `impl` headers and re-export globs count as production).

| # | Item | Acceptance criteria | Est. moved / prod / test | Depends on | Status | Commits |
| --- | --- | --- | --- | --- | --- | --- |
| 1 | `scripts/check-move.py` and its fixtures | The eleven fixture cases | 0 / 400 (Python) / 150 | — | Pending | |
| 2 | M1: the fold; visibility; `oracle` gated; ADR 0035 | Criterion 1 | 2 300 / +10 / 0 | 1 | Pending | |
| 3 | Splits of `run.rs` and `manifest.rs` | Criterion 4 | 4 900 / +200 / 0 | 1 | Pending | |
| 4 | Split of `lsm.rs` | Criterion 4 | 4 100 / +250 / 0 | 1 | Pending | |
| 5 | M2: cuts C1–C4, move C5 | Criterion 2 | 2 400 / +80 / +10 | 2, 4 | Pending | |
| 6 | Split of `index.rs` | Criterion 4 | 5 750 / +200 / 0 | 1 | Pending | |
| 7 | M4: Q1–Q5; the single-crate checks | Criterion 3 | 900 / +50 / +30 | 1 | Pending | |
| 8 | Probe lint → visibility; ADR 0024 | Criterion 5 | 0 / +20 / −60 | 4 | Pending | |

Expected net: about +800 production lines, nearly all import blocks of the 31 new files.

Review batches, with the script re-run by the reviewer: items 1–3 at `ultra` (the manifest's
byte layout and the run format are format trust boundaries, even when moved unchanged); items
4–5 at `ultra` (installs, retire and compaction in `lsm.rs`; the scan decides visibility at a
timestamp, and C2–C4 are not moves); items 6–7 at `ultra` (the index writer is the
synchronous apply path and `index/read.rs` decides visibility); item 8 at `high` with the
phase close. Each batch's done gate is one run of the full checks, with `--no-fail-fast`, on
the commit that holds the batch and its fixes.

## Cut rules

No item is cut by the coordinator (exit criterion 3). A move commit that the script rejects is
not pushed: either the difference is a path-prefix rewrite (declared in the trailer) or the
commit is not a move and is divided into a cut and a move. If a cut needs a behaviour change
this spec does not name, the item stops and the coordinator narrows it here (a logged
contract change) or asks the user.

## Outcome and retro

Filled in at phase close.
