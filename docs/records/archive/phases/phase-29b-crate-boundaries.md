# Phase 29b — Crate boundaries: moves and splits

- **Status:** Approved (2026-11-26, by the coordinator under delegation, decision-log row 93; two review rounds, log)
- **Log:** `docs/archive/phases/logs/phase-29b-log.md`
- **Plan section:** [P3 plan, Phase 29](../p3-plan.md#phase-29--deletion-and-crate-boundaries)
  (29a deletion; 29b moves and splits; 29c the foundation and index crates, rows 82 and 90)
- **ADRs:** amends ADR-0035 (decision 3 names `rizzdb-column` and its test oracle) and 0024
  (decision 1's `// probe:` lint); no new ADR. An ADR that cites a split or moved file by
  path or line (0031 and 0032 cite `index.rs`, 0034 the column scan) gets a dated note in the
  commit that moves the file.
- **References:** none studied; the phase moves existing code and designs no mechanism.
- **Depends on:** Phase 29a closed (the `testing` feature, retired traits, `ManifestV2`),
  including its rule that `loom` is a `[target.'cfg(loom)'.dependencies]` entry of
  `rizzdb-txn` (a crate's dev-dependency on itself makes cargo build its plain library under
  `--cfg loom`).
- **Gate for every claim:** local checks only, until GitHub Actions starts jobs (row 81).

## Goal and exit criteria

Move code to where it belongs without changing what it does. Every move is its own commit and
is checked mechanically; the few changes that are not moves are separate, small and named
here.

1. **`rizzdb-column` is gone:** its modules are `rizzdb_lsm::memtable`.
2. **The column scan lives in `rizzdb-lsm`** (`rizzdb_lsm::colscan`), with no dependency on a
   transaction type.
3. **The query AST lives in `rizzdb-query`;** `rizzdb-core` has no `query` module.
4. **Four files are split by ownership:** `rizzdb-txn/src/index.rs` and `lsm.rs`,
   `rizzdb-lsm/src/run.rs`, `rizzdb-log/src/manifest.rs`.
5. **The probe lint is replaced by visibility:** `Table`'s probe object is private to
   `table.rs`; the awk rule and its fixture are deleted.
6. **Every move commit passes `scripts/check-move.py` and `scripts/check-mir.sh`**, and the
   suite, the loom models and the crash campaign pass unchanged at each batch's gate.

P3's criterion "the production line count goes down" is judged at the end of Phase 29 (the
close of 29c), not here: splits add import blocks (see the estimates).

## Scope

In: the above. Out:

- `rizzdb-base`, `rizzdb-index`, `SyncWriter::as_any_mut`, the grouping of `EngineInner`'s
  fields: Phase 29c.
- The slot and dispatch lints: not replaceable by visibility (`Row::values` is public in
  `rizzdb-core`; Rust has no private enum variants). They stay.
- Any behaviour change. The non-move changes are listed as cuts.

## Design

### Move discipline

A **move commit** contains only: `git mv` or the re-homing of whole items; `mod`, `use` and
`pub use` lines; path-prefix rewrites; visibility keywords; `Cargo.toml` entries;
documentation paths; and what rustfmt does to the moved text. It may exceed 500 lines. A
moved test file takes its `proptest-regressions` file with it.

**`scripts/check-move.py REV`** (Python; `check-scripts.sh` is extended to lint
`scripts/*.py` and to run the script's fixture self-test) decides whether a commit is a
move. It needs no Rust parser: a lexer (strings, byte and raw strings, char literals against
lifetimes, nested block comments and line comments are single tokens, so a changed literal
is seen) and a brace-matched item splitter (`use`, `const`, `static`, `type` and `mod x;`
end at a depth-0 `;` with all three bracket kinds counted; everything else at its matching
`}`; attributes and doc comments attach to the item that follows). It fails hard on
`macro_rules!` or `#[macro_use]` in a split source (none of the four files has one). A multiset of lines is not enough: it rejects every split (a divided `impl`
block, a de-indented inline module, rustfmt's re-wrapping) and accepts real changes (reordered
match arms, a swapped `use`, a widened `pub`). The rules:

| Rule | What it checks |
| --- | --- |
| Tokens, not lines | Each item is compared as a token stream, with a `,` before `)`, `]` or `}` removed. Where the streams still differ (de-indentation and longer paths let rustfmt flatten `=> { expr }` and `\|x\| { expr }`), the script writes the source item, de-indented and with the declared rewrites applied, to a temporary file, runs the pinned `rustfmt` with the repository's configuration on it and compares that |
| Order-preserving | Each destination file's item sequence is a subsequence of the source's, in blocks that start at a top-level item or at a method (a method may leave the middle of an `impl` block). The script prints the **block map** (source range → destination file); the reviewer reads the map, not the lines |
| Divided `impl` blocks | A method is keyed by the header **of the `impl` block it came from**, attributes included (`index.rs` has four `impl IndexWriter` blocks, two of them under a test `cfg`). Allowed additions are exactly: a repeated header identical to that block's, with its closing brace; `//!` module doc lines; `mod` lines. Each is printed |
| Imports | `use` lines are not ignored, and are checked by name and scope: each name a destination imports has, after the declared rewrites, the path it had in the scope its items came from (a file imports `crate::sync::Ordering` at the top and `std`'s `Ordering` inside its test module; swapping them would silently remove loom coverage). Paths rooted in the split module itself (`self::child::*`, `super::…`, `pub use child::*`) are allowed and printed |
| Visibility | Every changed visibility keyword is printed. The ceiling is "not visible outside the split's root module" (`pub(super)` in a direct child, `pub(in crate::<root>)` in a grandchild) in a split and `pub(crate)` in a move; a wider one passes only for names given as `--allow-pub NAME` |
| Module attributes | The attributes of each new `mod` line equal those of the inline module or declaration it replaces; an attribute on a `mod` line that replaces nothing fails (this covers `cfg` and `#[path]`) |
| Existing destinations | Where the destination file exists already, or a file in the commit is edited without moving (the import sites), only added text is checked, and edited files must be token-equal after the rewrites |
| Rewrites | Only path prefixes ending in `::`, optionally scoped to a path glob (`--rewrite 'OLD=NEW@GLOB'`), recorded in the commit's `Move-Rewrites:` trailer; the reviewer runs exactly those |
| Comments | Compared too; only the declared path rewrites may differ |
| Other files | The full diff of non-`.rs` files is printed for reading |

Fixtures (a scratch repository built by the script's own test): must pass — a pure move, a
split with a divided `impl`, an inline test module turned into a file, a rustfmt-reflowed
line, a block-bodied match arm that rustfmt flattens on de-indentation; must fail — a changed
literal, swapped match arms, an attribute moved to a neighbouring item, a widened `pub`, a
swapped `use`, a `cfg` dropped from a `mod` line, a statement moved between bodies, a method
moved between two `impl` blocks of one type with different `cfg`. What the reviewer still
reads by eye: the visibility list, the intra-split import list, the non-`.rs` diff and the
cuts. A name collision through a glob or a missing import is a compile error, not a silent
change. The coordinator runs the script on each move commit and pastes its block map
into the log; the reviewer re-runs it.

**Split rule.** For each struct whose `impl` blocks are divided, the implementer chooses, and
the log lists the choice:

- the definition stays in the parent module and the `impl` blocks go to children (children see
  the parent's private fields; no field visibility changes); or
- the definition goes to a child with its main `impl`, and the fields, methods and private
  items that any other file of the split reads get the narrowest visibility that reaches the
  split's root module (the script lists them).

The parent keeps `pub use child::*` globs (a glob re-exports each item at the lower of its
own visibility and the glob's, so nothing widens; where a child has no `pub` item the glob is
a private `use child::*`, since rustc warns that a `pub use` of it re-exports nothing), so paths from outside
(`crate::index::IndexShared`, `rizzdb_log::manifest::RepKey`, the crate roots' `pub use`),
tests with `use super::*` and existing sibling imports (`manifest/edit.rs` imports 18 private
items of `manifest.rs`) still resolve.
Test files keep names ending in `tests.rs`; every path in `.config/nextest.toml` stays valid;
`scripts/count-lines.sh` gains each new test file in the commit that creates it.

**MIR equality (added on 2026-11-26, row 98).** The `ultra` review of the first batch got
`check-move.py` to print MOVE for commits that change behaviour through name resolution (an
import removed so that a glob takes over; an item moved beside a different binding of a name
it uses), through code leaving the build (a destination no `mod` line declares, or one behind
an unchanged `cfg`) and through `(x,)` against `(x)`. The script is fixed for each, but a
textual tool cannot be the only evidence. **A move or split commit is accepted only if, in
addition, `scripts/check-mir.sh REV` passes:** for every crate the commit touches, the MIR
that rustc emits (`--emit=mir`) before and after the commit is equal in the dev, test,
release and `--features testing` builds, after normalising module paths by the commit's
declared rewrites, spans and allocation ids; an item present on one side only fails. MIR is
the compiler's own answer to "does every name still resolve to the same item, and is every
item still built". It does not see comments, documentation or visibility, which the textual
script covers. For a move between crates the check compares the union of the two crates.
**In the release configuration a move between crates is compared with MIR inlining off**
(`--no-mir-inline`; row 100): the inliner treats a callee of the same crate differently from
one of another crate, so the optimised MIR of moved bodies differs by inlined scopes although
every body is the same before inlining. A split inside one crate must be equal in release as
built. What a move between crates does to the optimiser is a performance question, answered
by measurement (29c's latency report, the close measurement), not by this check. The tool
reads MIR through `-Zunpretty=mir` with `RUSTC_BOOTSTRAP` on the pinned stable toolchain
(plain `--emit=mir` trims paths, which would hide a changed module); that is acceptable for
a check tool and is never used to build the product.

Anything that is not a move is a **cut**: its own commit before the move it enables, small,
with its pin named below.

### M1 — `rizzdb-column` → `rizzdb_lsm::memtable`

- `crates/rizzdb-lsm/src/memtable/{mod.rs, delta.rs, log.rs, runs.rs, schema.rs, sync.rs,
  view.rs}`; `mod.rs` is the old `lib.rs` with its re-exports; `pub mod memtable`, not
  re-exported at the crate root.
- Commit 1, the move: `crate::` paths (19, two of them intra-doc links) become
  `crate::memtable::` (one uniform rewrite; `super::` would be wrong inside the nested test
  modules); the
  13 import sites change path (`EngineConfig.run_merge_policy`'s type is then
  `rizzdb_lsm::memtable::RunMergePolicy`); `rizzdb-column` leaves the workspace; the README's
  crate table; ADR-0035's dated amendment.
- Commit 2: the moved files' `pub(crate)` items (53) become `pub(super)`, so the fold does not
  widen them to all of `rizzdb-lsm`.
- The oracle (`delta.rs`: the P0 delta store, a test oracle) is already behind the `testing`
  feature: 29a's review of items 7–10 found it and it was gated there, in `rizzdb-column`'s
  own feature. The move carries the gate over to `rizzdb-lsm/testing`, and `rizzdb-column`'s
  feature goes with the crate; the loom command is run after the move, since the loom models
  reach the oracle only through the feature. In `count-lines.sh` the file stays in the
  production class.
- The loom command loses `-p rizzdb-column` (`AGENTS.md`, `ci.yml`); the count stays 43.
  `log.rs` sizes its pages with `cfg!(any(test, loom))`, now also true in `rizzdb-lsm`'s
  unit-test build; no such test builds a `DeltaWriter` today (recorded).

### M6 — file splits

| File | New files | What each owns |
| --- | --- | --- |
| `rizzdb-lsm/src/run.rs` | `run/format.rs` (constants, `Tree`, `Origin`, `RunValue`, encode and decode helpers, `RunProps`, `Footer`); `run/writer.rs` (`Put`, `RunOptions`, `RunWriter`); `run/block.rs` (`Block`, `Values`, `LazyCell`); `run/handle.rs` (`Index`, `Seek`, `Retire`, `RunHandle` open and properties, its `Drop`); `run/fetch.rs` (the read methods of `RunHandle`, `Touched`, `FetchSearch`, the gated counters); `run/cursor.rs` (`EntryRef`, `EntryValue`, `RunCursor`) | The on-disk vocabulary; the one job writing a file; the decoded unit the block cache owns; the open file and retire-on-drop; reads through the cache; one reader's iteration state |
| `rizzdb-log/src/manifest.rs` | `manifest.rs` (magic, names, `ManifestV2`, `ManifestDecode`, `newest_valid_manifest`); `manifest/entries.rs` (the entry types, `check_*`, `ManifestV2::validate`); `manifest/wire.rs` (`seal`, `check_crc`, `decode_v8`, the frame functions, every `put_*`/`get_*`, `ManifestV2`'s `serialize` and `decode_body`); `manifest/component_edit.rs` (`ComponentEdit`, `LsmTreeKind`, `apply_level_edit`) | The manifest as a value; the entry model and its invariants; the byte layout (the trust boundary); what a checkpoint install changes |
| `rizzdb-txn/src/lsm.rs` | `lsm/config.rs`; `lsm/env.rs`; `lsm/retained.rs`; `lsm/memtable.rs` (`MemWriter`, `MemRoot`, `Frozen`, `LsmRoot`, freeze and memtable merge); `lsm/apply.rs` (`impl ApplySink`); `lsm/read.rs` (`impl TableReader`, `LsmRowScan`, `impl ChunkSource`, `StorageView`, `SchemaSnapshot`); `lsm/flush.rs` (`FlushState`, `Uninstalled`, `IdleMarks`); `lsm/compact.rs` (`CompactionState`); `lsm/durable.rs` (`Durability`, `Capture`, `impl DurableComponent`, installs, retire); `lsm/index_trees.rs`; `lsm/probe.rs` (`impl TableProbe`, statistics, hook setters). `struct LsmAuthority` stays in `lsm.rs` | The embedder's configuration; the per-engine environment; GC accounting; the `writer` mutex and published roots; the commit section's write path; lock-free readers; the `flush` mutex; the per-tree compaction mutexes; the `durability` mutex and the manifest; ordered-index trees; inspection |
| `rizzdb-txn/src/index.rs` | `index/root.rs` (`PositionRoot`, `IndexRoot`, `position_mut`); `index/codes.rs` (`ValueCodes`, `LatestValues`); `index/shared.rs` (`IndexShared`, `IndexStats`, `Indexes`, `impl HasLower`); `index/writer.rs` (`IndexWriter`, apply, replay, settle, `LoadedIndexWriter`, `impl SyncWriter`); `index/writer/prune.rs` (`PruneCursor`, `select_batch`, `install_prune`); `index/keep.rs` (`Keeps`, `RowKeeps`, `row_keeps_bounded`); `index/maintain.rs` (`IndexBuild`, the `impl EngineInner` block); `index/read.rs` (the `impl Txn` block, `merge_*`); `index/check.rs` (the gated image and rule checks); `index/tests.rs`, `index/loom_tests.rs` | Published data readers own; the writer's private tables; state shared by readers, the task and the writer; the single writer under the commit mutex; the prune install; keep sets; engine glue; a transaction's read path; test support |

An item the table does not place goes to the file of the lock or state that owns it, and the
log lists it. **For `index.rs` the second form of the split rule is mandatory** for the types
Phase 29c moves (`IndexWriter`, `LoadedIndexWriter`, `IndexShared`, `IndexRoot`,
`PositionRoot`, `PositionState`, `ValueCodes`, `LatestValues`, the prune and keep types):
each lives in its child file with its `impl` blocks, and what `index/check.rs`,
`index/maintain.rs` and `index/tests.rs` read gets the narrowest visibility that reaches
`index` (`PruneCursor`'s field in `writer/prune.rs` needs `pub(in crate::index)`); 29c then
moves whole files, `index/check.rs` among them (it holds inherent `impl` blocks of the
moving types: the images, rule checks, `WriterImage`, `exact_root`), and replaces the field
reads by gated accessors. Each split is one commit (the `index.rs` split two: production, then the test
modules), checked by the script.

### M2 — the column scan → `rizzdb_lsm::colscan`

The scan (`lsm/colscan.rs`, `colscan/merge_all.rs`) has no transaction dependency but names
engine-side items. Each is cut in place first; `colscan_tests.rs` stays in `rizzdb-txn` (it
tests `LsmAuthority` through a fixture).

| Cut | Change | Logic-free? | Pinned by |
| --- | --- | --- | --- |
| C1 | `scan_stats.rs` goes to `rizzdb_lsm::scan_stats`; `rizzdb-txn` re-exports `ScanStats` and `capture_scan_stats`; `ScanCounters` and its `add` and `snapshot` become `pub`; two intra-doc links to engine items are reworded (so this is a cut with a move inside, not a pure move; the script runs with the doc lines printed). `ScanStats` keeps the engine's stream counters it has today | Yes | The script; the scan-statistics tests of `tests/column_scan.rs` |
| C2 | The scan takes `ColumnScanInput { hold: Box<dyn Send>, mems: Vec<DeltaRoot>, version: Arc<Version> }` instead of `Arc<LsmRoot>`; an associated function taking the root's `Arc` builds it (the loom switch's `Arc` is not a receiver type), cloning the version's `Arc` once per scan. `hold` is the first field, as `_root` is today (it drops before the sources); `mems` is the active memtable, then the frozen ones newest first, as the scan reads them; the scan calls `version.rows()` as today (the root already holds the version in a `std::sync::Arc`). The order among the sources is free: no published root holds two entries of one sequence at one timestamp (a flush swaps its frozen memtable for its run in one root, a compaction's inputs and outputs share no version, replay starts above `freeze_ts`); a debug assertion in the merge pins it (Phase 30a item 19) | Yes, apart from one reference-count increment per scan | `scan_equals_merge_all`, `column_engine_matches_model_on_3k_histories`, `tests/column_scan.rs`, `tests/column_tables.rs`; a compile-time assertion, added first, that the scan is `Send` |
| C3 | A small trait in the scan's module, `ColumnChunks { fn next_chunk(&mut self, max: usize) -> Result<ScanChunk> }` with `ScanChunk { batch, examined_through, more }`, implemented by `LsmColumnScan` and `MergeAllScan` in place of `ChunkedRead`; one adapter in `rizzdb-txn`, `ColumnRead<S: ColumnChunks>`, implements `ChunkedRead` by wrapping the batch in `Fetched::Columns`. `ChunkedRead` stays the engine's table-read contract; the `max == 0` check keeps a private copy in the scan | Yes: one more statically dispatched call per chunk | The same tests; `cold_column_table_fits_the_cache_at_encoded_size` |
| C4 | Private copies of `type Handle` and `row_id` in the scan; `MERGE_ALL` and its two functions go to `lsm/read.rs`, beside the call site; `LsmColumnScan`, `MergeAllScan`, `ColumnScanStats` become `pub` with doc comments | Yes | Compile; the no-feature clippy |
| C5 | The move to `crates/rizzdb-lsm/src/colscan.rs` and `colscan/merge_all.rs` (the latter under `feature = "testing"`); `count-lines.sh`'s support list follows `merge_all.rs` in the same commit | A move | The script |

### M4 — the query AST → `rizzdb-query`

`rizzdb_core::query` holds the AST and binder (about 630 production lines), the result
containers and four `From` impls for `Value`. The reference model evaluates bound queries and
every crate's tests use the model, so the test dependencies are untangled first.

| Step | Change |
| --- | --- |
| Q1 | A new workspace member `tests/seed` (`rizzdb-seed`) holds `seed.rs` (98 lines). The 41 unit-test sites under `crates/*/src` and the 8 sites in `rizzdb-lsm`'s integration tests use `rizzdb_seed`; `rizzdb-core` and `rizzdb-lsm` drop their `rizzdb-model` dev-dependency (for `rizzdb-lsm` this is also what lets the loom build stay clear of the engine); the model re-exports `seed`, so every other integration test is unchanged. Today's core ↔ model test cycle goes |
| Q2 | Inside `rizzdb-core`: the `From<…> for Value` impls go to `value.rs` (the orphan rule keeps them in core); `AccessPath` goes beside `Error` (so `Error::AccessPathUnavailable` is unchanged); `ResultSet`, `RowView`, `Rows` become `result.rs` beside `ResultBatch`. Until Q5, `rizzdb_core::query` re-exports them |
| Q3 | `rizzdb-txn` takes the model as a `[target.'cfg(not(loom))'.dev-dependencies]` entry, which keeps the model and the query crate out of the loom build (the engine's plain library itself builds under loom since 29a). The loom command is run after this step. `check-disallowed.sh` gains a rule with a fixture: `rizzdb_model` is not named under `crates/*/src` outside `rizzdb-bench` (a unit test using the model's query types would see two instances of `rizzdb-query`). Handed to 29c: `rizzdb-base` and `rizzdb-index` never dev-depend on the model |
| Q4 | The move: `CmpOp`, `Expr`, `col`, `lit`, `AggFunc`, `Agg` and its builders, `Order`, `Query`, `BoundExpr`, `BoundAgg`, `BoundQuery` and their tests go to `rizzdb-query/src/ast.rs`, re-exported at the crate root; `rizzdb-query` re-exports `AccessPath` and the result types. One `schema.rs` test binds a query through locals of its own: its binding assertions are **rewritten** as a `rizzdb-query` unit test that builds the same definitions (a cut, outside the script, listed in the log) |
| Q5 | The 47 import sites change (`rizzdb-bench` 16, `rizzdb-query` 26, the model 4, `rizzdb-txn/tests/common` 1); `rizzdb-model` gains a normal dependency on `rizzdb-query` and re-exports the AST, which is how `rizzdb-txn`'s integration tests keep naming `Query` without depending on the query crate |

Consequences, stated: `cargo test -p rizzdb-log` now compiles the engine (the model depends on
the query crate), and single-crate test builds mix feature settings that no workspace build
has (`rizzdb-log` with `testing`, the engine above it without). The full tier therefore gains
`cargo check -p <crate> --all-targets` for `rizzdb-log`, `rizzdb-lsm`, `rizzdb-txn` and
`rizzdb-model`, each alone (a compile check: warnings are accepted there on purpose);
`AGENTS.md`, the process document and `ci.yml` change with it. The README's crate table and
the `Cargo.toml` descriptions follow M1, M2 and M4 in their move commits. The
fast profile's duration before and after is logged.

### Probe lint → visibility

`Table.probe` becomes private to `table.rs`. `Table` gets named delegates for the six uses in
engine code (`key_count`, `version_count`, `changed_after`, `key_changed_after`, `lsm`, and
the gated `sink_calls`); the read-fault constructor in `testing.rs` that builds a `Table` by
literal becomes a method in `table.rs`. **`Table.storage` becomes private the same way**
(added on 2026-11-26 from the code review of 29a's item 6): since `TableStorage` was retired
the field hands engine code the whole `LsmAuthority`, hooks, inspection methods and the
unwrapped production traits included. `Table` gets named delegates for the background
storage calls the engine makes today (the storage task, the checkpoint capture, the build's
backfill, the `lsm_*` wrappers), and nothing else of `LsmAuthority` is reachable through a
`Table`. The awk probe rule, its fixture and the `// probe:`
markers are deleted in the same commit, with ADR-0024's dated amendment (its decision 1 says
the lint enforces the marker).

## Test plan

| Criterion | Check |
| --- | --- |
| 1–4 | `check-move.py` on every move and split commit (block maps in the log); `rizzdb_column` and `rizzdb_core::query` are gone from `crates/` and `tests/`; the suite passes with no test deleted |
| 2 | The differentials named in the cuts, in the default, tiny and column configurations |
| 3 | The loom command builds and runs 43 tests (also after M1 and after Q3); the new lint fixture; the four single-crate checks |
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
| 1 | `scripts/check-move.py` and its fixtures; `scripts/check-mir.sh`; `check-scripts.sh` lints `scripts/*.py` and runs the self-test | The thirteen fixture cases; the review's adversarial cases fail; MIR equality on the moves already made | 0 / 650 (Python) / 300 | — | Reviewed | `b3624c2` |
| 2 | M1: the fold; visibility; ADR-0035 | Criterion 1 | 2 300 / +10 / 0 | 1 | Reviewed | `f09c316`, `0c2c729` (script fix `b650b14`) |
| 3 | Splits of `run.rs` and `manifest.rs` | Criterion 4 | 4 900 / +200 / 0 | 1 | Reviewed | `83f3d95`, `7d351ec` |
| 4 | Split of `lsm.rs` | Criterion 4 | 4 100 / +250 / 0 | 1 | Reviewed | `ee4f204` (`count-lines.sh` fixes `a205156`) |
| 5 | M2: cuts C1–C4, move C5 | Criterion 2 | 2 400 / +80 / +10 | 2, 4 | Reviewed | `0bab2ae` (C1), `76cf20b`, `9aa3724` (C2), `929b74d` (C3), `27800a4` (C4), `b08ed1a` (doc cut), `252808e` (C5; MIR equal in dev, test and `testing`, in release with inlining off, row 100) |
| 6 | Split of `index.rs` | Criterion 4 | 5 750 / +200 / 0 | 1 | Reviewed | `29ab08f` (production), `ff2c632` (test modules); MIR equal for both |
| 7 | M4: Q1–Q5; the single-crate checks | Criterion 3 | 900 / +50 / +30 | 1 | Reviewed | `03c08b9` (Q1), `1ce790d` (Q2, a cut: `macro_rules!` in the source), `be79935` (Q3), `18936b3` (the schema-test cut), `c402add`, `68dc1a2` (cuts), `e59ccf2` (Q4 with Q5's import sites), `af87405` (the single-crate checks); script fix `deaed48`; verdicts: Q1 `03c08b9` and Q4 `e59ccf2` MOVE, MIR equal with `--no-mir-inline` (tool at `72f5527`, confirmed by the batch 3 review; re-run with the final tools at `90459db`: equal, release with MIR inlining 0 and 4 differences, explained in the log) |
| 8 | Probe lint → visibility; `Table.storage` private; ADR-0024 | Criterion 5 | 0 / +80 / −60 | 4 | Reviewed | `ce96619`; review fixes `2a153ad` (13), `0babbbb` (11), `6934bff` (12), `9a2d29c` (17), `24e3bf9` (15), `4350e73` (14) |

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

Closed on 2026-11-27 (decision-log row 106). **Every claim rests on local checks only**
(GitHub Actions still refuses jobs for billing; run `45972435628` on `4ad5649`).

| Criterion | Verdict | Verified by |
| --- | --- | --- |
| 1 `rizzdb-column` is gone | Met | `f09c316`; no `rizzdb_column` in `crates/` or `tests/`; batch 1 review |
| 2 The column scan lives in `rizzdb-lsm` | Met | Cuts C1–C4 and the move `252808e`; the differentials in the default, tiny and column runs; batch 2 review (its mutations of the scan input each fail a test) |
| 3 The query AST lives in `rizzdb-query` | Met | `e59ccf2`; no `rizzdb_core::query`; the loom build holds no model or query crate (43 tests); the four single-crate checks; batch 3 review |
| 4 Four files split by ownership | Met | `83f3d95`, `7d351ec`, `ee4f204`, `29ab08f`, `ff2c632`; reviews of batches 1–3 with a token-level comparison of their own |
| 5 The probe lint is replaced by visibility | Met | `ce96619`: `Table.probe` and `Table.storage` are private, no path leads from a `Table` to `&LsmAuthority`; the awk rule is gone; ADR-0024 amended; item 8 review |
| 6 Every move passes both tools; suite, loom and campaign unchanged | **Met, with one accepted verdict and one qualified one** | Table below. `f09c316` is NOT A MOVE by one line, the `pub mod memtable` the fold needs (accepted in batch 1). The two moves between crates and `252808e` are equal with MIR inlining off (rows 100, 103) |

**Verdicts with the final tools (`90459db`).** MOVE and EQUAL as built: `83f3d95`, `7d351ec`,
`ee4f204`, `29ab08f`, `ff2c632`. MOVE and EQUAL with `--no-mir-inline`: `252808e`, `03c08b9`
(inlined release: 0 differences), `e59ccf2` (inlined release: 4 bodies, inliner scopes and
renumbered locals). `f09c316`: one accepted line, EQUAL. The cuts `0bab2ae` and `1ce790d` are
not moves and are EQUAL in MIR.

**Full checks on `4ad5649`** (one run in a separate worktree, `--no-fail-fast`): format, both
clippy runs, the lint script, the whole suite (1 336 of 1 336), doctest, release clippy, loom
(43), both documentation builds, `check-bench-plain.sh`, the tiny-LSM run (1 336 of 1 336),
the column-primary run (1 336 of 1 336), the four single-crate checks, the script lint
(shellcheck run) and a crash campaign (seeds 3400–3449, 300 of 300) passed.

**What differed from the design.**

- **The tools were the phase's largest item.** `check-move.py` and `check-mir.sh` were
  estimated at 650 lines of Python and one review; they took three review rounds, each of
  which built commits that change behaviour and pass. After the third, both tools resolve a
  name to every binding some configuration may give it (row 103); 133 and 44 self-test cases.
- **Release MIR is not comparable across a crate move as built.** The inliner sees other
  callees after the move. The verdict uses inlining off; a second, inlined run is read and
  explained (rows 100, 103).
- **Item 8 cost +206 production lines, not +80:** private fields need 36 forwarding methods
  on two wrapper types.
- **Two sets of commits reached `main` before their MIR verdict** through another agent's
  push of the shared checkout (rows 101, 102); both were later verified and stay (row 104).
  From then on the coordinator alone pushes.
- **One finding left the phase:** the column scans' tie on an equal `(sequence, ts)` goes to
  Phase 30a (row 105).

**Retro.**

- **Did CI run?** No.
- **Did any required review not happen?** No. Batches 1–3 at `ultra`, item 8 at `high`. As
  in 29a, the `code-review` skill at `max` made one pass each time; the depth came from the
  reviewers' own comparisons, mutations and adversarial commits. No review found a behaviour
  change in Rust code; all blocking and major findings were in the tools and lints.
- **Estimates against actuals.** Production: estimated about +800, actual +671 (57 242 →
  57 913 by `count-lines.sh`; P3 baseline 57 373, so +540 against it). Tests: +50 (68 776 →
  68 826). Python: about 650 estimated, several times that built.
- **Suggestion box:** 16 entries from this phase; see the phase-close report. The costliest:
  two committing agents in one checkout (a private-index recipe, a push owner); a cross-crate
  MIR run needs about 26 GB of scratch and ran the disk to 98 %; an estimate for "make a field
  private" must count the methods reached through it.
- **Process change made already:** `AGENTS.md` names both tools and the cross-crate flags;
  the coordinator owns every push while agents share a checkout.
