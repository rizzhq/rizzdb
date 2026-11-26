# Phase 29b log

Spec: [phase-29b-crate-boundaries.md](../phase-29b-crate-boundaries.md). Every claim rests on
**local checks only** until GitHub Actions starts jobs again (row 81).

## Implementation notes

- **2026-11-26, inputs.** The spec was written from a read-only design study of the code at
  `910bbdc` (moves M1–M6, their order, the cuts each needs).
- **2026-11-26, item 1 (`b3624c2`): `scripts/check-move.py`.** 1 769 lines (1 560 without
  blank and comment lines; estimate 650), standard library only; the self-test
  `scripts/tests/check_move_test.py` 501 lines (estimate 300), 34 cases in scratch
  repositories, about 10 s with 8 workers; `check-scripts.sh` lints `scripts/*.py` and
  `scripts/tests/*.py` (ruff, `py_compile`) and runs it (it now needs `git` and `rustfmt`). Usage
  is in the script's header, with the rules and the limits. The size is the name resolution:
  the import rule resolves names through `use` trees, globs and module declarations of both
  trees (loaded from git as needed), which the 650-line estimate did not cost.
- **Fixtures** (case → expected → actual; all as expected). The spec's thirteen: pure move →
  pass → pass; split with a divided `impl` (two `impl Store` blocks, one under `#[cfg(test)]`,
  each repeated in the child; two `pub(super)`; `pub use write::*`) → pass → pass, headers,
  visibility and intra-split imports printed; inline test module → file → pass → pass;
  rustfmt-reflowed line (a call wrapped with a trailing comma at depth 8, one line at depth 4) →
  pass → pass without the fallback; block-bodied match arm flattened on de-indentation → pass →
  pass through the rustfmt fallback (printed); changed literal, swapped match arms, attribute
  moved to a neighbour, widened `pub` (`pub(crate)` → `pub` in a move), swapped `use`
  (`crate::sync::Arc` → `std::sync::Arc`), `cfg` dropped from a `mod` line, statement moved
  between bodies, method moved between two `impl Store` blocks with different `cfg` → fail →
  fail, each naming file and line. Added: reordered struct field → fail; changed comment →
  fail; raw string with braces, `'{'`, `b"}"` and lifetimes → pass; two items swapped in a
  destination → fail; two items swapped within one file → fail; rewrite in the trailer → pass;
  the same rewrite only on the command line → fail; malformed rewrite (`crate::old=crate::new`)
  → exit 2; a trailer rewrite that does not cover the change → fail; widened `pub` with
  `--allow-pub g` → pass; `super::a::g` moved one module deeper → fail; `macro_rules!` in a
  split source → fail; `#[path]` on the new `mod` line → fail; `mod b;` removed while `b.rs`
  stays → fail; file rename with its `mod` line → pass; a `#[cfg(test)] use` re-imported
  without the `cfg` → fail; `use super::StdArc as Arc` that reaches `std`'s `Arc` where the
  items had `crate::sync::Arc` → fail; an edited file that moves nothing → fail; a `\`-continued
  string de-indented → pass; the same string with a changed word → fail; equal `const T` in two
  test modules (one `pub(crate)`) both moved to files → pass with no visibility change.
- **Real history** (a full clone in the scratchpad; `/home/user/nexdb` is shallow). Moves:
  Phase 19's `8d32dc5` (stats.rs), `fb752b1` (ddl.rs), `717bc6c` (lsm_control.rs), `b71aca2`
  (retention.rs), `1076b03`, `e3f6a2a`, `dc9ab43`, `2f1d6e0` → MOVE, 0.3–1.0 s each.
  `d51fd42` ("move lib.rs's tests into lib_tests.rs") → NOT A MOVE: its new `mod tests;` and
  `mod derived_tests;` carry `#[path = …]` (the module rule; correct by the spec). `4e6601b`
  (`EngineConfig` into config.rs) → NOT A MOVE: one doc link became
  ``[`SimClock`](crate::SimClock)`` (not a prefix rewrite; correct by the comment rule).
  Non-moves: `c1b803d` (an `impl<'e> Txn<'e>` header rewritten as `impl Txn<'_>`, a new method;
  49 differences), `79a93c4` (fields into `TestHooks`; 292, 37 s, nearly all rustfmt
  fallback on same-named pairs), `503c3b3` (87), `9867e73` (23) → NOT A MOVE. A sweep of the
  200 newest commits: no crash; the 121 without `.rs` files pass (diff printed), the 79 with
  code fail (all deletions or features).
- **Rehearsal** (a scratch worktree at `77f871e`, own target dir; nothing pushed). (1)
  `manifest.rs`'s entry types (`SystemEntry` … `DerivedState`, 343 lines) and `check_tree`,
  `check_component` into `manifest/entries.rs`, the parent keeping `mod entries; pub use
  entries::*;`; split rule: the second form (each type moves with its `impl` blocks); what the
  parent and `edit.rs` call gets `pub(super)` (`RepKey::encode`, `RepKey::decode`,
  `check_component`). `cargo check -p nexdb-log --all-targets` and clippy `-D warnings` clean
  after `cargo fmt`; the script: MOVE, 2 blocks (106–448, 929–990), 7 moved `impl` headers, 3
  visibility changes and the `pub use` printed, 3 intra-split imports, 0.1 s. Injected, each
  NOT A MOVE: two arms of `DerivedState::persisted` swapped; `check_component` as `pub(crate)`
  ("beyond `nexdb_log::manifest`"); `FileRef` imported from `crate::vfs`. While making it
  compile: `REP_RETIRED_PROJECTION =>` without its import is a binding, so the match silently
  changes; rustc warns (unreachable pattern, unused variable) and clippy `-D warnings` stops
  it; the script cannot see it (a limit, in the header). (2) `index.rs`'s inline `mod tests`
  and `mod loom_tests` into `index/tests.rs` and `index/loom_tests.rs` (2 914 lines, `cargo
  check -p nexdb-txn --all-targets` and the loom lib-test check clean). The first run failed
  wrongly twice, both fixed: the de-indented `\`-continued assert messages (the whitespace after
  a line-continuing `\` is now dropped before comparing, as Rust does) and `const T` present in
  both modules, matched across them (equal items now prefer the same module, then the same
  visibility). Then MOVE in 0.9 s, one item through the fallback. Injected, each NOT A MOVE:
  `#[cfg(all(test, not(loom)))]` dropped from `mod tests;` (the line, and 12 imports whose
  effective `cfg` widened); `crate::sync::AtomicU64` in `loom_tests.rs` replaced by `std`'s.
  (3) Timing: one synthetic commit moving both test modules and twelve `IndexWriter` /
  `LoadedIndexWriter` blocks with five free functions into `index/writer.rs` (4 150 lines; not
  compiled): MOVE in 0.9 s, 2 rustfmt runs. The script is linear in the moved lines; the cost
  is rustfmt runs on differing same-named pairs (about 0.15 s each).
- **Refinements of the rules** (none weakens one): a string's whitespace after a
  line-continuing `\` is not compared (Rust skips it); equal items prefer the same module;
  plain comments separated by a blank line are items of their own, and comments attached to a
  `use`, a `mod` line or a container header are split off as their own items (so they must move
  too); a `use` carries its `cfg` and its modules' `cfg`, which may only narrow; paths starting
  with `self::` or `super::` (and `crate::` across crates) in moved code must name the same
  item unless rewritten; a removed `mod` line whose file stays fails; a `--rewrite` not in the
  trailer is analysed but fails the run; a move out of a crate root counts as a split of the
  root (ceiling `pub(crate)`, the same as a move's), so its imports from the root print as
  intra-split. `rustfmt` gets `--config-path <repo>` only when the repository has a
  `rustfmt.toml` (it refuses a directory without one; this repository has none, so the
  defaults `cargo fmt` uses apply); it runs in the repository root, so `rust-toolchain.toml`
  pins it.
- **Limits** (the script's header lists them; the reviewer reads these by eye): names through
  a glob are not checked one by one; name resolution follows the workspace's modules only, not
  re-exports outside the split; macro-generated items, `include!` and `#[path]` outside the
  changed `mod` lines are invisible; a pattern constant turned binding (above); a rewrite's
  glob matches the source path or a detected rename's new path, not the destination of an item
  leaving a file that stays; the name a visibility change is listed under is the identifier
  after the keyword (the type for a tuple-struct field); module paths come from the layout and
  `Cargo.toml`. What the reviewer reads: the visibility list, the intra-split imports, the
  module declarations and docs, the non-`.rs` diff, the cuts.
- **2026-11-26, item 1 follow-up (found by item 2's move, coordinator's decision): three fixes
  to `check-move.py`, fixtures first.** The fold of `nexdb-column` (a crate root moved into a
  module of another crate) was rejected for two reasons that are not differences, and one
  rewrite glob matched more than it said:
  (i) every `pub use` of the old crate root failed "re-exports beyond the ceiling": the check
  never compared with the source's own re-export. Now a visible `use` passes when its source
  scope had the same re-export (the same item after the rewrites) at the same or a narrower
  reach, printed "as in the source"; a new or widened one still fails unless `--allow-pub`.
  (ii) No import of a single-file integration test (`tests/t.rs`) resolved: `file_of` looked for
  `tests/lib.rs`, so a `use` line that rustfmt moved within its group failed "no scope its items
  came from imports". Crate roots of their own (`tests/`, `benches/`, `examples/`, `src/bin/`,
  their `<name>/main.rs`, and `src/main.rs`, which was read as `src/lib.rs`) now resolve to
  their own file. (iii) Rewrite globs were `fnmatch` (`*` crosses `/`): `@crates/nexdb-lsm/src/*`
  also hit `src/memtable/*`. Now `*` and `?` stay within one path component and `**` crosses
  `/`. Fixtures (8 new, 42 in all, all as expected): a crate root's `pub use child::Item` folded
  into `parent/mod.rs` → pass; the same with `pub(crate)` widened to `pub` → fail; a `pub use`
  the source did not have → fail; an integration test's `use zeta::Arc` rewritten to
  `alpha::parent::Arc` and reordered → pass; the same line importing `std::sync::Arc` → fail
  (naming both paths); the same reorder in `src/bin/tool.rs` → pass; `@src/*` on an edit in
  `src/c/inner.rs` → fail; `@src/**` → pass. Real history re-run (a full clone): the eight moves
  (`8d32dc5`, `fb752b1`, `717bc6c`, `b71aca2`, `1076b03`, `e3f6a2a`, `dc9ab43`, `2f1d6e0`) →
  MOVE; `d51fd42` (2), `4e6601b` (2), `c1b803d` (49), `503c3b3` (87), `9867e73` (23) → NOT A
  MOVE as before; `79a93c4` → NOT A MOVE with 211 differences instead of 292: the 81 gone were
  all "no scope its items came from imports" on integration tests' `use nexdb_txn::…` lines
  (fix ii), no other difference changed. Limit kept and documented: a shared helper such as
  `tests/common/mod.rs` is still taken for a crate of its own.
- **2026-11-26, item 2 (`f09c316` the move, `0c2c729` visibility): `nexdb-column` is
  `nexdb_lsm::memtable`.** Before it, `b650b14` (item 1's follow-up above): the first version of
  the move was stopped, not pushed, when the script rejected it, and the coordinator chose to
  fix the script first.
  - **The move, `f09c316`.** `git mv` of the six files and of `lib.rs` (as `memtable/mod.rs`,
    its re-exports unchanged); `pub mod memtable;` in `nexdb-lsm` (not re-exported at the
    root) with three added `//!` lines in its crate docs. `crate::` in the moved files: 20
    occurrences on 20 lines, not the spec's 19: 16 code paths, 3 intra-doc links (`delta.rs`,
    `runs.rs`, `schema.rs`) and one code span in a comment (`view.rs`'s loom model,
    "`crate::sync` shim"). Import sites: 13, as the spec says: `nexdb-lsm`'s library 4
    (`flush.rs` 1, `iter.rs` 1, `keylog.rs` 2), its `tests/tree.rs` 1, `nexdb-txn` 8 (`lsm.rs`
    3 with `EngineConfig`'s `run_merge_policy` field type, `config.rs` 2, `lsm/colscan.rs` 1,
    `colscan/merge_all.rs` 1, `loom_read_guard/mod.rs` 1); rustfmt re-sorted six of the
    `use` lines. The trailer has five scoped rewrites (accepted by the coordinator: the spec
    allows several path-prefix rewrites scoped by glob): `crate::=crate::memtable::` and
    `nexdb_column::=nexdb_lsm::memtable::` on `crates/nexdb-column/src/*` (the second because
    the script resolves the moved files' `crate::` imports to absolute crate paths),
    `nexdb_column::=crate::memtable::@crates/nexdb-lsm/src/*`,
    `nexdb_column::=nexdb_lsm::memtable::` on `crates/nexdb-lsm/tests/*` and
    `crates/nexdb-txn/**`. **`scripts/check-move.py f09c316`: MOVE (0.9 s)**, no extra flags.
    Block map (8): `delta.rs:1-356` (30 items), `log.rs:1-654` (71), `lib.rs:1-4` → `mod.rs`
    (4), `runs.rs:1-145` (19), `schema.rs:1-26` (5), `sync.rs:1-80` (8), `view.rs:1-985` (56),
    each to the same lines of `crates/nexdb-lsm/src/memtable/<file>`; and
    `loom_read_guard/mod.rs:83-132` in place (1 item, through the rustfmt fallback: the
    re-sorted `use` in the test body). Impl headers 0. Visibility (19, no keyword changed): the
    15 `pub use` of `mod.rs` and its `oracle`, each "as in the source"; the four
    `pub(crate) use` of loom's and `std`'s atomics in `sync.rs`. Intra-split imports 0.
    Modules (12): `pub mod memtable` new; the other 11 (`mod delta` … `mod view`, the inline
    `oracle`, `tests` ×2, `arena_tests`, `loom_tests`) each replace the same declaration with
    the same attributes. Module docs: the three `//!` lines. Non-`.rs` files (11): `ci.yml`,
    `AGENTS.md`, `Cargo.lock`, `Cargo.toml`, `README.md`, `crates/nexdb-column/Cargo.toml`
    (deleted), the two dependents' `Cargo.toml`, ADR 0026, ADR 0035, the ADR index.
  - **Files outside `crates/` and why.** `Cargo.toml` (the workspace dependency), `Cargo.lock`
    (the package and two dependency entries); `AGENTS.md` and `.github/workflows/ci.yml` (the
    loom command loses `-p nexdb-column`; still 43 tests); the README (six crates; the crate
    table's `nexdb-lsm` row holds the delta log; the boundary sentence); ADR 0035 (an
    `Amended:` header line and a dated section: decision 3's crate is `nexdb_lsm::memtable`,
    the oracle is behind `nexdb-lsm/testing`), the ADR index row; ADR 0026 (a dated one-line
    note: it names the crate in its context and decision 6; by name, not by path; kept by the
    coordinator). No other ADR names the crate. Unchanged, checked: `scripts/count-lines.sh`
    (it finds crates by directory and lists no `nexdb-column` path; `memtable/delta.rs` counts
    as production, as before), `scripts/check-disallowed.sh` (no rule names the crate's
    paths; the `crates/*/src` rules cover the new paths as they covered the old),
    `.config/nextest.toml` (none of the 14 test names is listed), the process document (its
    text has no loom command). Inside `crates/`, beyond the moves: `nexdb-lsm`'s
    `Cargo.toml` (description; the loom and `testing` comments name the delta log and its
    oracle) and `nexdb-txn`'s (`testing` no longer names `nexdb-column/testing`; `nexdb-lsm/testing`
    was already there). No dependency was added: `nexdb-lsm` already had `nexdb-core`,
    `loom` under `cfg(loom)`, `nexdb-model`, `proptest` and its self dev-dependency with
    `testing`. No `proptest-regressions` existed.
  - **Visibility, `0c2c729`.** The 53 `pub(crate)` of `log.rs` (15), `runs.rs` (9), `sync.rs`
    (2) and `view.rs` (27) are `pub(super)`: `memtable` for items of a direct child, and for
    the 10 inside `view.rs`'s `pub(super) mod tests`, `memtable::view` (nothing outside that
    file uses them). No `nexdb-lsm` code outside `memtable` uses any of the 53 (it compiles).
    Proof that only the keyword changed: a script over `git diff -U0 0c2c729^ 0c2c729` pairs
    each removed line with its added line and checks that replacing `pub(crate)` by
    `pub(super)` gives it: "visibility-only: 53 lines, 53 `pub(crate)` -> `pub(super)`" in the
    four files, nothing else. `check-move.py 0c2c729` also prints MOVE (narrowing only).
  - **`cfg!(any(test, loom))` page sizes.** `ROW_PAGE_WORDS` and `NODE_SLOTS` (`log.rs`) size
    only the `RowSet` a `DeltaWriter` owns. No `nexdb-lsm` unit test under `src/` outside
    `memtable` builds a `DeltaWriter` (none names it); `keylog.rs`'s unit and loom tests build
    an `ArenaWriter`, which does not use them; `tests/tree.rs` builds one, but an integration
    test links the library built without `cfg(test)`. Nothing changed.
  - **Test names.** `cargo nextest list --workspace` before (`3a35b20`) and after: 1 335 both;
    the 14 `nexdb-column …` tests are `nexdb-lsm memtable::…` (3 `delta::tests`, 1
    `log::arena_tests`, 10 `view::tests`), and with that mapping the lists are equal: 0 lost,
    0 new. After `0c2c729` the list is unchanged. Loom: 43 (nexdb-lsm 3, nexdb-txn 40) after
    each commit.
  - **Line count** (`count-lines.sh`, production / support / test). Before: `nexdb-column`
    1 040 / 0 / 684, `nexdb-lsm` 8 237 / 0 / 7 344, total 57 242 / 2 821 / 68 776. After both
    commits: `nexdb-lsm` 9 278 / 0 / 8 028, total 57 243 / 2 821 / 68 776. Production +1 (the
    `pub mod memtable;` line); tests unchanged.
  - **Checks, local only.** On each of `b650b14`, `f09c316` and `0c2c729`: fmt, clippy
    (`--all-targets`; `--lib --bins`), `check-disallowed.sh`, `cargo nextest run --workspace
    --profile ci --no-fail-fast` (1 279 run; on `f09c316` `eshop_paced_analytics_skips_above_its_capacity`
    failed once and passed alone, the known load-sensitive test; otherwise all passed);
    `check-scripts.sh` on `b650b14`. On `f09c316` and `0c2c729` also: the loom command (43,
    `-D warnings`), release clippy, both documentation builds with `-D warnings`, `cargo test
    --doc --workspace`, `check-bench-plain.sh` (11 commands), `cargo tree -e features,no-dev
    … | grep -c 'testing\|verify'` = 0.

## Review log

Spec review, round 1 (fresh agent, 2026-11-26, code at `503c3b3`): not approvable; 3
blocking, 9 major, 10 minor. The reviewer confirmed as correct: `pub(super)` for the fold,
the nextest paths, the lints on the new file names, that unit tests use only the model's
seed, the import-site counts and that every plan item and triage row of Phase 29 is covered
by 29a, 29b or 29c.

| Item | Source | Finding (symbol or file) | Resolution |
| --- | --- | --- | --- |
| spec | round 1, 1 (blocking) | A line-multiset move check rejects every split: divided `impl` blocks add header lines, inline test modules are de-indented, rustfmt re-wraps | Fixed: `check-move.py` compares token streams per item and allows exactly a repeated `impl` header, module docs and `mod` lines |
| spec | round 1, 2 (blocking) | The multiset rule accepts logic changes (reordered arms and fields, a moved attribute, a swapped `use` such as the loom `Arc` for `std`'s, widened visibility, a `cfg` lost on a `mod` line, free-form rewrites) | Fixed: order-preserving block map, import-set rule, visibility ceiling, module-attribute rule, prefix-only rewrites recorded in a trailer, comments compared; eleven fixture cases |
| spec | round 1, 3 (blocking) | The split rule (struct in the parent, no field visibility change) contradicted the file tables and 29c's hand-over (`IndexWriter` in `writer.rs` is invisible to `check.rs` and the tests; `keep` had no source file; `run.rs` needs field widening; unplaced `lsm.rs` items; `manifest/edit.rs`'s private imports) | Fixed: two allowed forms, chosen and logged per struct, `pub(super)` as the ceiling; private `use child::*` globs in the parent; for `index.rs` the second form is mandatory for the types 29c moves; `index/keep.rs`; the unplaced items placed or ruled |
| spec | round 1, 4 (major) | The probe delegates did not match the markers (`latest` is never called through `Table.probe`; a literal in `testing.rs` builds a `Table`) | Fixed: six delegates; that constructor becomes a method in `table.rs` |
| spec | round 1, 5 (major) | ADR 0024 decision 1 promises the lint the item deletes | Fixed: a dated amendment in item 8 |
| spec | round 1, 6 (major) | `nexdb-txn`'s integration tests name `Query` and cannot depend on the query crate | Fixed: the model re-exports the AST |
| spec | round 1, 7 (major) | After the model depends on the query crate, single-crate test builds mix feature settings no check builds | Fixed: four `cargo check -p <crate> --all-targets` in the full tier |
| spec | round 1, 8 (major) | `count-lines.sh` would count the split-out test files as production; `memtable/delta.rs`'s class | Fixed: test files added in the commit that creates them; the oracle file stays in the production class |
| spec | round 1, 9 (major) | Review levels below the process for format, compaction and visibility code | Fixed: batches 1–3 at `ultra`; item 8 at `high` |
| spec | round 1, 10 (major) | `rows: Levels` clones a map per scan; `hold` field order; the `Any + Sync` bound | Fixed: `version: Arc<Version>`, `hold: Box<dyn Send>` as the first field |
| spec | round 1, 11 (major) | A generic adapter cannot call an inherent method on two types | Fixed: a small trait `ColumnChunks` in the scan's module |
| spec | round 1, 12 (major) | Split estimates low by 3–5 × (import blocks count as production) | Fixed: re-estimated (+800 for the phase); the line-count criterion is judged at Phase 29's end |
| spec | round 1, 13–15 (minor) | The `schema.rs` test tail cannot move alone; `nexdb-lsm`'s integration tests use the seed; the scope of `cfg(not(loom))` | Fixed: a rewritten test, named as a cut; 41 + 8 sites; only `nexdb-txn` needs the gate, and 29c's crates never dev-depend on the model |
| spec | round 1, 16–19 (minor) | Counts in M1; the oracle in ADR 0035's amendment; `scan_stats.rs`'s doc links and visibility; C4's destination file | Fixed |
| spec | round 1, 20–22 (minor) | A one-off scratch check; ADRs citing split files; proptest regression files | Fixed: dropped; a note rule in the header; in the move discipline |

Spec review, round 2 (a second fresh agent, 2026-11-26): "approvable with listed fixes"; no
blocking design gap; 6 major, 6 minor. All applied; no third round. Verified with no finding:
the six probe delegates, that unit tests use only the model's seed, `nexdb-bench`'s
dependency on the model, the review levels and the ADR amendments.

| Item | Source | Finding (symbol or file) | Resolution |
| --- | --- | --- | --- |
| spec | round 2, 1 (major) | Private `use child::*` globs break paths from outside the split module, and the import rule rejected the globs and every sibling import | Fixed: `pub use child::*` (a glob never widens an item); intra-split paths are allowed and printed |
| spec | round 2, 2 (major) | De-indentation and longer paths let rustfmt flatten block-bodied arms and closures, which the comma rule does not absorb | Fixed: on a token difference the script formats the de-indented, rewritten source with the pinned rustfmt and compares that; a fixture |
| spec | round 2, 3 (major) | 29a's self dev-dependency makes cargo build the plain `nexdb-txn` under loom, where `loom` is only a dev-dependency; M1's gated oracle is reachable under loom only through that path | Fixed: stated as a precondition here and as a contract clarification in the 29a spec (`loom` as a `cfg(loom)` normal dependency); the loom command runs after M1's third commit and after Q3 |
| spec | round 2, 4 (major) | The split rule named only fields; methods and private items cross the cuts too; one grandchild file needs more than `pub(super)` | Fixed: "fields, methods and private items"; the ceiling is "not visible outside the split's root module" |
| spec | round 2, 5 (major) | The move check must be specified as a lexer and a brace-matched splitter; methods keyed by their source `impl` header; imports by name and scope; existing destinations; the size | Fixed: specified; 650 lines of Python and 300 of fixtures |
| spec | round 2, 6 (major) | `crate::` → `super::` is wrong inside nested modules of the folded crate; `mod delta` must be gated with its oracle | Fixed: `crate::memtable::`; gated together |
| spec | round 2, 7–8 (minor) | Scoped rewrites for Q4/Q5; a temporary re-export after Q2; the `schema.rs` assertions are mid-test; `LsmRoot`'s builder cannot take the loom `Arc` as a receiver | Fixed |
| spec | round 2, 9 (minor) | `index/check.rs` holds inherent `impl` blocks of moving types; 29a's spec said `as_any_mut` is 29b's | Fixed: named as a moving file (29c lists it); the 29a spec says 29c |
| spec | round 2, 10–12 (minor) | `check-scripts.sh` lints only the gateway; the single-crate checks (`nexdb-lsm` instead of `nexdb-query`); ADRs and the README following moved files | Fixed |

- **2026-11-26, contract change (coordinator).** Item 8 also makes `Table.storage` private
  behind named delegates. Source: the code review of 29a's item 6 (finding 3): with
  `TableStorage` retired, the field exposes `LsmAuthority`'s hooks and inspection methods
  without the probe marker, and the unwrapped production traits. No call site uses that
  today; visibility is where this phase closes such gaps.
