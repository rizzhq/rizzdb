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
- **Real history** (a full clone in the scratchpad; `/home/user/rizzdb` is shallow). Moves:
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
  `check_component`). `cargo check -p rizzdb-log --all-targets` and clippy `-D warnings` clean
  after `cargo fmt`; the script: MOVE, 2 blocks (106–448, 929–990), 7 moved `impl` headers, 3
  visibility changes and the `pub use` printed, 3 intra-split imports, 0.1 s. Injected, each
  NOT A MOVE: two arms of `DerivedState::persisted` swapped; `check_component` as `pub(crate)`
  ("beyond `rizzdb_log::manifest`"); `FileRef` imported from `crate::vfs`. While making it
  compile: `REP_RETIRED_PROJECTION =>` without its import is a binding, so the match silently
  changes; rustc warns (unreachable pattern, unused variable) and clippy `-D warnings` stops
  it; the script cannot see it (a limit, in the header). (2) `index.rs`'s inline `mod tests`
  and `mod loom_tests` into `index/tests.rs` and `index/loom_tests.rs` (2 914 lines, `cargo
  check -p rizzdb-txn --all-targets` and the loom lib-test check clean). The first run failed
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
  to `check-move.py`, fixtures first.** The fold of `rizzdb-column` (a crate root moved into a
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
  their own file. (iii) Rewrite globs were `fnmatch` (`*` crosses `/`): `@crates/rizzdb-lsm/src/*`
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
  all "no scope its items came from imports" on integration tests' `use rizzdb_txn::…` lines
  (fix ii), no other difference changed. Limit kept and documented: a shared helper such as
  `tests/common/mod.rs` is still taken for a crate of its own.
- **2026-11-26, item 2 (`f09c316` the move, `0c2c729` visibility): `rizzdb-column` is
  `rizzdb_lsm::memtable`.** Before it, `b650b14` (item 1's follow-up above): the first version of
  the move was stopped, not pushed, when the script rejected it, and the coordinator chose to
  fix the script first.
  - **The move, `f09c316`.** `git mv` of the six files and of `lib.rs` (as `memtable/mod.rs`,
    its re-exports unchanged); `pub mod memtable;` in `rizzdb-lsm` (not re-exported at the
    root) with three added `//!` lines in its crate docs. `crate::` in the moved files: 20
    occurrences on 20 lines, not the spec's 19: 16 code paths, 3 intra-doc links (`delta.rs`,
    `runs.rs`, `schema.rs`) and one code span in a comment (`view.rs`'s loom model,
    "`crate::sync` shim"). Import sites: 13, as the spec says: `rizzdb-lsm`'s library 4
    (`flush.rs` 1, `iter.rs` 1, `keylog.rs` 2), its `tests/tree.rs` 1, `rizzdb-txn` 8 (`lsm.rs`
    3 with `EngineConfig`'s `run_merge_policy` field type, `config.rs` 2, `lsm/colscan.rs` 1,
    `colscan/merge_all.rs` 1, `loom_read_guard/mod.rs` 1); rustfmt re-sorted six of the
    `use` lines. The trailer has five scoped rewrites (accepted by the coordinator: the spec
    allows several path-prefix rewrites scoped by glob): `crate::=crate::memtable::` and
    `rizzdb_column::=rizzdb_lsm::memtable::` on `crates/rizzdb-column/src/*` (the second because
    the script resolves the moved files' `crate::` imports to absolute crate paths),
    `rizzdb_column::=crate::memtable::@crates/rizzdb-lsm/src/*`,
    `rizzdb_column::=rizzdb_lsm::memtable::` on `crates/rizzdb-lsm/tests/*` and
    `crates/rizzdb-txn/**`. **`scripts/check-move.py f09c316`: MOVE (0.9 s)**, no extra flags.
    Block map (8): `delta.rs:1-356` (30 items), `log.rs:1-654` (71), `lib.rs:1-4` → `mod.rs`
    (4), `runs.rs:1-145` (19), `schema.rs:1-26` (5), `sync.rs:1-80` (8), `view.rs:1-985` (56),
    each to the same lines of `crates/rizzdb-lsm/src/memtable/<file>`; and
    `loom_read_guard/mod.rs:83-132` in place (1 item, through the rustfmt fallback: the
    re-sorted `use` in the test body). Impl headers 0. Visibility (19, no keyword changed): the
    15 `pub use` of `mod.rs` and its `oracle`, each "as in the source"; the four
    `pub(crate) use` of loom's and `std`'s atomics in `sync.rs`. Intra-split imports 0.
    Modules (12): `pub mod memtable` new; the other 11 (`mod delta` … `mod view`, the inline
    `oracle`, `tests` ×2, `arena_tests`, `loom_tests`) each replace the same declaration with
    the same attributes. Module docs: the three `//!` lines. Non-`.rs` files (11): `ci.yml`,
    `AGENTS.md`, `Cargo.lock`, `Cargo.toml`, `README.md`, `crates/rizzdb-column/Cargo.toml`
    (deleted), the two dependents' `Cargo.toml`, ADR 0026, ADR 0035, the ADR index.
  - **Files outside `crates/` and why.** `Cargo.toml` (the workspace dependency), `Cargo.lock`
    (the package and two dependency entries); `AGENTS.md` and `.github/workflows/ci.yml` (the
    loom command loses `-p rizzdb-column`; still 43 tests); the README (six crates; the crate
    table's `rizzdb-lsm` row holds the delta log; the boundary sentence); ADR 0035 (an
    `Amended:` header line and a dated section: decision 3's crate is `rizzdb_lsm::memtable`,
    the oracle is behind `rizzdb-lsm/testing`), the ADR index row; ADR 0026 (a dated one-line
    note: it names the crate in its context and decision 6; by name, not by path; kept by the
    coordinator). No other ADR names the crate. Unchanged, checked: `scripts/count-lines.sh`
    (it finds crates by directory and lists no `rizzdb-column` path; `memtable/delta.rs` counts
    as production, as before), `scripts/check-disallowed.sh` (no rule names the crate's
    paths; the `crates/*/src` rules cover the new paths as they covered the old),
    `.config/nextest.toml` (none of the 14 test names is listed), the process document (its
    text has no loom command). Inside `crates/`, beyond the moves: `rizzdb-lsm`'s
    `Cargo.toml` (description; the loom and `testing` comments name the delta log and its
    oracle) and `rizzdb-txn`'s (`testing` no longer names `rizzdb-column/testing`; `rizzdb-lsm/testing`
    was already there). No dependency was added: `rizzdb-lsm` already had `rizzdb-core`,
    `loom` under `cfg(loom)`, `rizzdb-model`, `proptest` and its self dev-dependency with
    `testing`. No `proptest-regressions` existed.
  - **Visibility, `0c2c729`.** The 53 `pub(crate)` of `log.rs` (15), `runs.rs` (9), `sync.rs`
    (2) and `view.rs` (27) are `pub(super)`: `memtable` for items of a direct child, and for
    the 10 inside `view.rs`'s `pub(super) mod tests`, `memtable::view` (nothing outside that
    file uses them). No `rizzdb-lsm` code outside `memtable` uses any of the 53 (it compiles).
    Proof that only the keyword changed: a script over `git diff -U0 0c2c729^ 0c2c729` pairs
    each removed line with its added line and checks that replacing `pub(crate)` by
    `pub(super)` gives it: "visibility-only: 53 lines, 53 `pub(crate)` -> `pub(super)`" in the
    four files, nothing else. `check-move.py 0c2c729` also prints MOVE (narrowing only).
  - **`cfg!(any(test, loom))` page sizes.** `ROW_PAGE_WORDS` and `NODE_SLOTS` (`log.rs`) size
    only the `RowSet` a `DeltaWriter` owns. No `rizzdb-lsm` unit test under `src/` outside
    `memtable` builds a `DeltaWriter` (none names it); `keylog.rs`'s unit and loom tests build
    an `ArenaWriter`, which does not use them; `tests/tree.rs` builds one, but an integration
    test links the library built without `cfg(test)`. Nothing changed.
  - **Test names.** `cargo nextest list --workspace` before (`3a35b20`) and after: 1 335 both;
    the 14 `rizzdb-column …` tests are `rizzdb-lsm memtable::…` (3 `delta::tests`, 1
    `log::arena_tests`, 10 `view::tests`), and with that mapping the lists are equal: 0 lost,
    0 new. After `0c2c729` the list is unchanged. Loom: 43 (rizzdb-lsm 3, rizzdb-txn 40) after
    each commit.
  - **Line count** (`count-lines.sh`, production / support / test). Before: `rizzdb-column`
    1 040 / 0 / 684, `rizzdb-lsm` 8 237 / 0 / 7 344, total 57 242 / 2 821 / 68 776. After both
    commits: `rizzdb-lsm` 9 278 / 0 / 8 028, total 57 243 / 2 821 / 68 776. Production +1 (the
    `pub mod memtable;` line); tests unchanged.
  - **Checks, local only.** On each of `b650b14`, `f09c316` and `0c2c729`: fmt, clippy
    (`--all-targets`; `--lib --bins`), `check-disallowed.sh`, `cargo nextest run --workspace
    --profile ci --no-fail-fast` (1 279 run; on `f09c316` `eshop_paced_analytics_skips_above_its_capacity`
    failed once and passed alone, the known load-sensitive test; otherwise all passed);
    `check-scripts.sh` on `b650b14`. On `f09c316` and `0c2c729` also: the loom command (43,
    `-D warnings`), release clippy, both documentation builds with `-D warnings`, `cargo test
    --doc --workspace`, `check-bench-plain.sh` (11 commands), `cargo tree -e features,no-dev
    … | grep -c 'testing\|verify'` = 0.
- **2026-11-26, item 3 (`83f3d95` `run.rs`, `7d351ec` `manifest.rs`): the two splits by
  ownership.** Each is one split commit; `scripts/check-move.py <commit>` with no flag and no
  `Move-Rewrites:` trailer (no path needed a rewrite: every moved `super::`/`crate::` path
  names the same item) prints **MOVE** for both (0.2 s and 0.1 s), rustfmt fallback 0. No
  limit of the script was hit: `thread_local!` (fetch counters, under `cfg(feature =
  "testing")`) and the plain comment above it moved as one item; the `cfg`-gated methods
  (`chunk_offset`, `read_chunk_unaccounted`) and `cfg` fields were attributed like any other.
  - **`run.rs` → `run.rs` + `run/{format,writer,block,handle,fetch,cursor}.rs`.** Block map
    (12): `run.rs:52-416` → `format.rs:10-378` (34 items); `418-997` → `writer.rs:21-600`
    (25); `1000-1148` → `handle.rs:23-171` (7); `1151-1666` → `block.rs:14-529` (24);
    `1669-1689` → `fetch.rs:18-38` (2); `1691-1716` → `handle.rs:174-199` (3); `1738-1993` →
    `handle.rs:202-457` (4); `1995-2091` → `fetch.rs:41-137` (5); `2093-2184` →
    `handle.rs:459-550` (15); `2186-3109` → `fetch.rs:139-1062` (45); `3112-3132` →
    `handle.rs:554-574` (1); `3135-3343` → `cursor.rs:11-219` (14). Retained in the parent:
    the module docs and `struct RunHandle` (`1718-1735`). Impl headers (19), all "moved" (from
    the line given): `impl Block` (1237), `impl<'a> EntryRef<'a>` (3158), `impl RunCursor`
    (3229), `impl RunHandle` ×3 in `fetch.rs` (1749, 2568, 2706), `impl<'a> Touched<'a>`
    (2850), `impl Tree` (81), `impl Origin` (161), `impl RunProps` (271), `impl Footer` (365),
    `impl Index` (1016), `impl Seek<'_>` (1703), `impl std::fmt::Debug for RunHandle` (1737),
    `impl RunHandle` in `handle.rs` (1749), `impl Drop for RunHandle` (3111), `impl RunOptions`
    (455), `impl Default for RunOptions` (466), `impl RunWriter` (512). The 1749 block is
    divided between `handle.rs` and `fetch.rs`, each with the same header; the 2568 and 2706
    blocks moved whole. Modules (6): new `mod block` … `mod writer` (files, no attributes).
    Module docs (8 lines): one or two `//!` lines per child.
  - **Split rule, `run.rs`.** `RunHandle` (the one struct with divided `impl` blocks): the
    first form, its definition stays in `run.rs`, so its 13 fields keep their visibility. Its
    methods: `handle.rs` has `open`, `open_format`, `with_cache`, `on_drop`, `run`, `id`,
    `name`, `tree`, `table`, `props`, `filter`, `block_count`, `metadata_bytes`, `format`,
    `zones`, `groups`, `count_column_values`, `grouped`, the `Debug` and `Drop` impls;
    `fetch.rs` has `block` … `block_as`, `chunk` … `get_as` (`may_contain_prefix`,
    `may_contain` and `corrupt_block` among them) and the two later blocks (`versions_of`,
    `get_sorted`; `get_sorted_groups`).
  - **Visibility, `run.rs` (41 keywords, each `private` → `pub(super)`, each for a reader in
    another file of the split; the script lists them).** `Block`'s seven fields (`keys`,
    `key_ends`, `ts`, `values`, `encoded_len`, `charge`, `grown`) and `Values`: `fetch.rs`
    (`group_from_chunks` builds a `Block` literal with `Values::Chunks`); `Block::search`:
    `cursor.rs`; `block_for_cursor`: `cursor.rs`; `count_row_materialized`: `block.rs`;
    `decode_value`: `block.rs`; `RunProps::heap_bytes`: `handle.rs` (`metadata_bytes`);
    `put_bytes`: `writer.rs`; `get_bytes`: `block.rs`, `handle.rs`; `Footer`, its ten fields,
    `encode`, `decode`: `writer.rs` (builds and encodes it) and `handle.rs` (decodes, reads
    each field); `u32_at`: `block.rs`, `handle.rs`, `writer.rs`; `Index`: `run.rs` (the field
    type of `RunHandle`); `Index.count`: `fetch.rs`, `cursor.rs`; `IndexEntry` and its four
    fields, `Index::entry`, `search`, `search_from`: `fetch.rs`, `cursor.rs` (`IndexEntry` is
    the return type of `entry`); `Seek::before`: `cursor.rs`, `fetch.rs`; `RunHandle::grouped`:
    `fetch.rs`, `cursor.rs`. Each was checked to be needed: a script removed each keyword in
    turn and kept it only where `cargo check -p rizzdb-lsm` (all targets with all features;
    the library without features; release with all features) failed or warned; one, `Index.bytes`,
    was not needed and stayed private. Plus the six `pub use child::*` globs.
  - **Intra-split imports, `run.rs` (46).** The six globs; and `use super::{…}` in each
    child, every name resolving to the same `rizzdb_lsm::run::X` "as in the source": `block.rs`
    `RunValue`, `TRAILER_LEN`, `Tree`, `count_row_materialized`, `decode_value`, `get_bytes`,
    `u32_at`; `cursor.rs` `Block`, `RunHandle`, `RunValue`, `Seek`; `fetch.rs` `Block`,
    `RunHandle`, `RunValue`, `Seek`, `Tree`, `Values`; `handle.rs` `FOOTER_LEN`, `Footer`,
    `MAX_BLOCK_ENTRIES`, `RUN_HEADER_LEN`, `RunHandle`, `RunProps`, `TRAILER_LEN`, `Tree`,
    `get_bytes`, `u32_at`; `writer.rs` `DEFAULT_BLOCK_BYTES`, `DEFAULT_BLOOM_BITS_PER_KEY`,
    `Footer`, `MAX_BLOCK_ENTRIES`, `Origin`, `RUN_HEADER_LEN`, `RunProps`, `RunValue`, `Tree`,
    `encode_owner_value`, `encode_row_value`, `put_bytes`, `u32_at`. Each child imports the
    other names from the paths `run.rs` imported them from; unused ones are left out.
    **Narrowed `cfg` on imports (allowed by the import rule, which accepts only narrowing):**
    names used only in intra-doc links are imported under `#[cfg(doc)]` (`rizzdb_core::Error`
    in `run.rs` for the module docs' `Error::StorageCorrupted`/`Error::Io`; `RunRef` in
    `format.rs`; `crate::bloom::key_hash` in `fetch.rs`), since rustc reports an import used
    only by a doc link as unused; `rizzdb_core::Error` in `cursor.rs` is used only by a
    `debug_assertions` check, so it is imported under `#[cfg(debug_assertions)]` (release
    clippy flagged it otherwise).
  - **Placed beyond the table, `run.rs`.** `DEFAULT_GROUP_ENTRIES`, `DEFAULT_GROUP_BYTES` →
    `writer.rs` (`RunOptions`' defaults, between its struct and its `impl` in the source); `u32_at`,
    `u64_at`, `put_bytes`, `get_bytes` → `format.rs` (encode and decode helpers); `IndexEntry` →
    `handle.rs` (with `Index`); `ChunkMode`, `part_of` → `fetch.rs` (chunk reads and their
    cache part); `arc_str_bytes`, `value_heap_bytes`, `materialized_heap` → `block.rs` (a
    block's charge); `sparse_row` → `fetch.rs` (the projected reads build it); `struct
    RunHandle` → `run.rs` (split rule above).
  - **`manifest.rs` → `manifest.rs` + `manifest/{entries,wire,component_edit}.rs`.** Block
    map (10): `manifest.rs:90-102` → `wire.rs:19-31` (2 items: `seal`, `check_crc`);
    `108-450` → `entries.rs:9-351` (32); `539-698` → `wire.rs:33-192` (6); `737-943` →
    `wire.rs:194-403` (13); `945-1006` → `entries.rs:354-415` (2); `1026-1054` →
    `wire.rs:406-434` (1, `serialize`); `1082-1180` → `wire.rs:436-534` (1, `decode_body`);
    `1192-1237` → `entries.rs:418-463` (1, `validate`); `1293-1604` →
    `component_edit.rs:13-324` (5); `1607-1641` → `entries.rs:466-500` (1, `check_lsm_shape`).
    Impl headers (11): moved `impl std::fmt::Display for LsmTreeKind` (1375), `impl
    ComponentEdit` (1430), `impl Default for LsmTree` (163), `impl LsmTree` (171), `impl
    IndexTreeState` (219), `impl LsmEntry` (238), `impl TableComponent` (346), `impl RepKey`
    (391), `impl DerivedState` (438); **repeated** `impl ManifestV2` in `entries.rs` and
    `wire.rs` (both from the block at 1008). Modules (3): new `mod component_edit`, `mod
    entries`, `mod wire` (files, no attributes); `mod edit;`, its `pub use edit::{…}` and
    `#[cfg(test)] mod tests;` stay unchanged in the parent. Module docs (5 lines).
  - **Split rule, `manifest.rs`.** `ManifestV2` (the one struct with a divided `impl`
    block): the first form, its definition stays in `manifest.rs`, no field changes. The
    parent keeps `decode_outcome` (block 504) and, of the block at 1008, `encode`, `decode`,
    `decode_checked`, `check`, `min_replay_from`, `max_replay_from`, `persisted_derived`,
    `files`; `wire.rs` has `serialize`, `decode_body`; `entries.rs` `validate`.
  - **Visibility, `manifest.rs` (19 keywords, `private` → `pub(super)`).** `RepKey::encode`,
    `RepKey::decode`: `wire.rs` (`put_derived`, `get_derived`, `unsupported_entry_kind`) and
    `edit.rs`; `check_component`, `check_lsm_shape`: `component_edit.rs` (`ComponentEdit::apply`);
    `validate`: `manifest.rs` (`encode`, `check`) and `wire.rs` (`decode_body`); `check_crc`,
    `decode_v8`, `serialize`: `manifest.rs`; `seal`, `put_entry`: `tests.rs` (through its `use
    super::*`); `unsupported_entry_kind`, `put_file_ref`, `get_file_ref`, `put_run`, `get_run`,
    `put_component`, `get_component`, `put_derived`, `get_derived`: `edit.rs` (its existing
    `use super::{…}`, unchanged). Checked the same way (all targets with all features, the
    library alone, release): `decode_body` was not needed and stayed private. Plus two `pub use
    child::*` globs. **Interpretation:** `wire.rs` has no `pub` item, so `pub use wire::*`
    draws rustc's "glob import doesn't reexport anything with visibility `pub`" (an
    `unused_imports` warning, an error under `-D warnings`); the parent has a private `use
    wire::*;` instead, which reaches the same names in `manifest`, `edit.rs` and `tests.rs` (a
    `pub use` glob would re-export them at `pub(super)` reach, the same).
  - **Intra-split imports, `manifest.rs` (46).** The three globs; `component_edit.rs`
    `IndexTreeState`, `LsmTree`, `MAX_LSM_LEVELS`, `RunRef`, `TableComponent`,
    `check_component`, `check_lsm_shape`, and `LsmEntry` under `#[cfg(doc)]` (an intra-doc link
    to `LsmEntry::merge_indexes`); `entries.rs` `LsmTreeKind`, `MAX_LSM_LEVELS`, `ManifestV2`,
    `REP_RETIRED_PROJECTION`; `wire.rs` 30 names (`DERIVED_STATE_REBUILD_REQUIRED`,
    `DerivedEntry`, `DerivedState`, `EDIT_HEADER_LEN`, `ENTRY_KIND_VERSION`, `EditDecodeError`
    → `manifest::edit::EditDecodeError`, `FIXED_LEN`, `FullStateEntry`, `IndexTreeEntry`,
    `IndexTreeState`, the six `KIND_*`, `LsmEntry`, `LsmTree`, `MANIFEST_V8_MAGIC`,
    `MAX_LSM_LEVELS`, `MIN_RUN_REF_LEN`, `ManifestDecode`, `ManifestEdit` →
    `manifest::edit::ManifestEdit`, `ManifestV2`, `REP_RETIRED_PROJECTION`, `RepKey`,
    `RunRef`, `SALT_AT`, `SystemEntry`, `TableComponent`, `parse_manifest_name`), each "as in
    the source". The rehearsal's hazard recurred and was caught as predicted: before
    `entries.rs` imported `REP_RETIRED_PROJECTION`, `RepKey::decode`'s arm was a binding
    (rustc: unused variable, unreachable patterns). `tests.rs` reads the parent's `IndexId`,
    `Reader` and `Writer` imports through `use super::*`; the parent's library code no longer
    uses them, so the parent imports them under `#[cfg(test)]` (no test file changed).
  - **Placed beyond the table, `manifest.rs`.** All constants (`MANIFEST_V8_MAGIC` through
    `MIN_RUN_REF_LEN`, public and private) stay in the parent with the magic: they are shared by
    `wire.rs`, `entries.rs` (`MAX_LSM_LEVELS`), `component_edit.rs`, `edit.rs` and the parent,
    and children read the parent's private items without a visibility change; `parse_number`
    with the names; the "Format 2" and "Edits" banner comments; `snapshot_frame_len`,
    `newer_binary`, `edit_frame_at`, `unsupported_entry`, `unsupported_entry_kind`, `put_entry`
    → `wire.rs` (frame and entry decoding); `check_lsm_shape` → `entries.rs` (a `check_*`;
    its only caller is `ComponentEdit::apply`).
  - **ADRs citing the files by path or line (`grep docs/adr/`):** 0029 (`run.rs:63`, `Tree`)
    and 0036 (`manifest.rs:1229`, `1229-1295`, `ComponentEdit`), each a dated one-line note in
    its split's commit (the script prints both as the non-`.rs` diff). No other ADR cites
    either file.
  - **Test names.** `cargo nextest list --workspace` at `3ca6bc0` and after each split: 1 335
    lines, identical (`diff` empty). No test file changed. `.config/nextest.toml` names no
    path of these files; `count-lines.sh` unchanged (no new test file; its
    `manifest/tests.rs` and `manifest/edit_tests.rs` entries still resolve).
  - **Line count** (`count-lines.sh`, production / support / test). Before (`3ca6bc0`):
    `rizzdb-log` 8 090 / 1 147 / 12 711, `rizzdb-lsm` 9 278 / 0 / 8 028, total 57 243 / 2 821 /
    68 776. After `83f3d95`: `rizzdb-lsm` 9 348 (+70), total 57 313. After `7d351ec`:
    `rizzdb-log` 8 129 (+39), total 57 352 / 2 821 / 68 776; tests and support unchanged. The
    +70: 52 import lines (the children's `use` blocks and four `#[cfg]` attributes, minus the
    parent's pruned ones), 6 `mod` and 6 `pub use` lines, 2 for the repeated `impl RunHandle`
    header and brace, 4 from rustfmt re-wrapping `decode_value`'s signature after `pub(super)`.
    The +39: 27 import lines (two `#[cfg(test)]` and one `#[cfg(doc)]` among them, and the
    private `use wire::*`), 3 `mod` and 2 `pub use` lines, 4 for two repeated `impl ManifestV2` headers and braces, 3 from re-wrapping
    `get_derived`'s signature (counted by stripping `use`/`mod` lines: bodies 2 610 → 2 616
    and 1 207 → 1 214).
  - **Checks, local only.** On each split: fmt, clippy (`--all-targets`; `--lib --bins`;
    `--all-targets --release`), `check-disallowed.sh`, `cargo nextest run --workspace
    --profile ci --no-fail-fast` (1 279 run; on `83f3d95`
    `eshop_paced_analytics_skips_above_its_capacity` failed once and passed alone, the known
    load-sensitive test; on `7d351ec` all passed), both documentation builds with `-D
    warnings`, the loom command of `AGENTS.md` (43: `rizzdb-lsm` 3, `rizzdb-txn` 40),
    `cargo nextest run --no-fail-fast -p rizzdb-lsm -p rizzdb-log` (425 passed, 1 skipped) and
    `-E 'binary(recovery_v2) | binary(crash_loop)'` (69 passed).
  - **Crash campaign** after both splits, `scripts/crash-campaign.sh 3100` (on `01d8010`, which
    holds both; its sources are those of `7d351ec`), `summary.txt`:
    ```text
    crash campaign: seeds 3100-3149 x storage {reference lsm column} x async {0 50} %, --rows 300 --iterations 2, backups on, per-run limit 600 s
    binary: rizzdb-experiment, profile release-checked, commit 01d801067f97562bc725ab4e4c3fa2100472de62
    status: complete
    runs: 300, passed: 300, failed: 0, elapsed: 410 s
    ```
- **2026-11-26, item 1 follow-up (`a205156`): `scripts/count-lines.sh`'s robustness fixes**
  (the coordinator's answer (c) on item 3; the script's review at the 29a close, findings 3–8
  and 11). Fixtures first: `count-lines.sh --self-test` builds a scratch git repository and runs
  the counting function on it (11 cases); `check-scripts.sh` runs it. The old inline-module
  pattern run on the same fixtures fails three cases (it counts `feature = "testing"` and
  `not(test)` modules as test, and the self-check below then reports the file). What each new
  check catches:
  - **The `cfg` predicate.** An inline module counts as test only when its column-0
    `#[cfg(…)]` names `test` or `loom` as a word outside `not(…)` and outside string literals
    (nested `not(all(test, loom))` is removed whole). Fixtures: `test`, `loom`, `all(test,
    not(loom))` → test; `feature = "testing"`, `not(test)`, `any(feature = "test",
    not(all(test, loom)))` → production; `#[cfg(test)] fn` → production (as before).
  - **A listed file that does not exist** (test or support list): an error naming it, exit 1,
    nothing on stdout (fixtures: one of each list).
  - **Completeness:** a tracked file under `crates/*/src` named `*tests.rs` (so `tests.rs`,
    `loom_tests.rs`) or `*_loom.rs`, or under a `loom_*/` directory, that is not in the test
    list is an error (fixtures: `more_tests.rs`, `tests.rs`, `x_loom.rs`, `loom_model/m.rs`).
    At HEAD every such file is listed.
  - **The module self-check:** per file, the test-gated inline modules (a test `cfg` attribute
    at any indentation, then only attributes, comments or blank lines, then `mod name {`,
    outside a counted test module) must equal the modules the counter entered; otherwise an
    error naming the file and both numbers (fixtures: an indented `#[cfg(test)] mod tests` in a
    production module; a comment between the attribute and the `mod` line). At HEAD: 68 test
    modules, all entered.
  - **Robustness:** `export LC_ALL=C`; the files are `git ls-files -- 'crates/*.rs'` (read from
    the working tree; an untracked file is not counted, a tracked file missing from the working
    tree is an error; fixtures for both); `awk` runs in a command substitution checked for its
    status and its output's shape, and the table is printed only after every file is counted,
    so a failure leaves no partial output with exit 0. Usage errors exit 2.
  - **Totals** (production / support / test) at `4955312`, before → after: `rizzdb-lsm` 9 348 /
    0 / 8 028 → 9 353 / 0 / 8 023; every other crate unchanged; total 57 352 / 2 821 / 68 776 →
    57 357 / 2 821 / 68 771. The +5 production / −5 test are `memtable/mod.rs`'s `oracle`
    module (finding 3: `#[cfg(feature = "testing")]`, `#[doc(hidden)]`, `pub mod oracle {`, its
    `pub use`, `}`). No file changed class. `check-scripts.sh`: ok (shellcheck on 10 scripts,
    the 42 `check-move.py` cases, the 11 `count-lines.sh` cases).
  - **Interpretation:** "count `git ls-files` content" is read as "the tracked files, from the
    working tree": measuring a commit means a clean tree (the after-counts of item 4 are taken
    at its commit).
- **2026-11-26, item 4 (`ee4f204`): the split of `rizzdb-txn/src/lsm.rs` by ownership.** One
  split commit; **`scripts/check-move.py ee4f204`: MOVE (0.3 s)**, no flag, no `Move-Rewrites:`
  trailer (no path needed a rewrite; `colscan::…` paths in the moved scan resolve through `use
  super::colscan`), rustfmt fallback 0. The commit was generated by a script from the file at
  `a205156` (line ranges per item and per method, the import blocks from the parent's
  `use` lines by the names each child uses), then `cargo fmt`; every visibility keyword was
  added in answer to a privacy error of rustc (E0603/E0616/E0624/E0451), none speculatively;
  unused imports were removed by the compiler's own warnings in each configuration.
  - **Files.** `lsm.rs` (parent: module docs, imports, `mod colscan`, `mod publish` and its
    `use`, the eleven `mod` lines, nine globs, `type Handle`, `struct LsmAuthority`,
    `std_lock`, `mod tests`); `lsm/config.rs`, `env.rs`, `retained.rs`, `memtable.rs`,
    `apply.rs`, `read.rs`, `flush.rs`, `compact.rs`, `durable.rs`, `index_trees.rs`,
    `probe.rs`. 4 028 lines → 176 in the parent and 4 060 in the children.
  - **Block map (61)** as printed: `apply.rs` ← 3435–3666 (14 items); `compact.rs` ← 931–942,
    974–984, 1443–1478 (2), 1517–1520, 1930–1936, 2020–2026, 2461–2609 (3), 2670–2849 (2);
    `config.rs` ← 79–350 (19); `durable.rs` ← 895–916 (2), 1194–1200, 1221–1380 (3),
    1423–1426, 1964–1967, 2048–2052, 2215–2459 (4), 3670–3879 (7); `env.rs` ← 372–487 (8);
    `flush.rs` ← 879–892 (2), 918–929, 944–972 (3), 1395–1400, 1428–1441, 1938–1951 (3),
    1969–2018 (3), 2028–2046, 2054–2176 (3), 2611–2668 (4); `index_trees.rs` ← 1532–1730 (7),
    1740–1745; `memtable.rs` ← 759–876 (15), 1013–1017, 1414–1416, 1480–1515 (2), 1756–1808
    (4), 2178–2213 (2), 4016–4019; `probe.rs` ← 1019–1069 (2), 1186–1191, 1402–1412 (2),
    1522–1530, 1732–1738, 1747–1754, 1810–1904 (5), 1953–1962, 3986–4011 (4); `read.rs` ←
    71–75, 353–370, 986–1011, 1071–1101 (3), 1202–1204, 1210–1218, 1382–1386, 1418–1421,
    1906–1928, 2851–3431 (23); `retained.rs` ← 492–756 (15), 1388–1393, 3883–3982 (4),
    4021–4024 (blocks without a count hold one item). Retained in the parent: the module docs,
    `type Handle` (490), `struct LsmAuthority` (1104–1183), `std_lock` (1206–1208), the `mod`
    lines.
  - **Impl headers (32)**, all "moved" (from the source line): `impl LsmAuthority` (1220) in
    eight files — `compact.rs`, `durable.rs`, `flush.rs`, `index_trees.rs`, `memtable.rs`,
    `probe.rs`, `read.rs`, `retained.rs` (the block is divided; each part has the same
    header); `#[cfg(all(test, not(loom)))] impl LsmAuthority` (4014) in `memtable.rs` and
    `retained.rs` (divided); whole: `impl ApplySink for LsmAuthority` (3434, `apply.rs`),
    `impl DurableComponent for LsmAuthority` (3669, `durable.rs`), `impl Gc for LsmAuthority`
    (3882, `retained.rs`), `impl TableProbe for LsmAuthority` (3985), `impl std::fmt::Debug
    for LsmAuthority` (1185, both `probe.rs`), `impl TableReader for LsmAuthority` (3025),
    `impl crate::chunked::ChunkSource for LsmAuthority` (3327), `impl<'a> LsmRowScan<'a>`
    (3272), `impl ChunkedRead for LsmRowScan<'_>` (3300), `impl SchemaSnapshot` (1087, all
    `read.rs`), `impl Default for RowStorage` (97), `impl RowStorage` (112), `impl Default for
    LsmConfig` (206), `impl LsmConfig` (218, all `config.rs`), `impl std::fmt::Debug for LsmEnv`
    (407), `impl LsmEnv` (415, `env.rs`), `impl Uninstalled` (888, `flush.rs`), `impl
    MemWriter` (770), `impl MemRoot` (803), `impl Tokened for Frozen` (847), `impl
    Sources<MemRoot, Frozen, Version>` (858, all `memtable.rs`), `impl RetainedLog` (521,
    `retained.rs`). Modules (11): new `mod apply` … `mod retained` (files, no attributes);
    `mod colscan`, `pub(crate) mod publish` and `#[cfg(all(test, not(loom)))] mod tests` stay.
    Module docs: 15 `//!` lines (one or two per child).
  - **The divided `impl LsmAuthority` (74 methods; the gated block's 2 apart):**

    | File | Methods | Which |
    | --- | --- | --- |
    | `memtable.rs` | 9 (+1 gated) | `load`, `fresh_writer`, `mem_root`, `publish_mem`, `freeze_locked`, `freeze_at`, `freeze`, `memtable_merge`, `install_memtable_merge`; gated `active_is_empty` |
    | `read.rs` | 9 | `with_batch`, `schema`, `storage_view`, `row_in`, `rows_in`, `columns_in`, `multi_get_per_key`, `owner_in`, `missing_row` |
    | `flush.rs` | 16 | `start_storage`, `tuning_options`, `mark_task_dead`, `task_dead`, `storage_started`, `flush_oldest`, `flush_step`, `flush_retry_at`, `spill`, `flush_locked`, `flush_failed`, `flush_step_locked`, `tree_activity`, `mark_flushed`, `mark_explicit_idle`, `tree_traffic` |
    | `compact.rs` | 10 | `group_bounds`, `compaction`, `compaction_state`, `corruption`, `compaction_retry_at`, `compact`, `compact_all`, `compact_level0`, `compact_step`, `install_compaction` |
    | `durable.rs` | 10 | `build`, `new`, `open`, `durable`, `allocate`, `retire`, `install_flush`, `install_edit`, `swap_version`, `installed_locked` |
    | `index_trees.rs` | 8 | `index_list`, `index_building`, `backfill_write`, `backfill_merge`, `install_backfill`, `retire_files`, `index_trees`, `index_upper_bytes` |
    | `probe.rs` | 11 | `set_install_hook`, `set_flush_hook`, `trees`, `level0_runs`, `row_runs`, `group_histogram`, `status`, `memtables_of`, `table`, `config`, `run_ids` |
    | `retained.rs` | 1 (+1 gated) | `with_retained_cap`; gated `retained_len` |
    | `config.rs`, `env.rs`, `apply.rs` | 0 | |

    **Placements I was unsure about** (for the reviewer): the constructors `build`, `new`,
    `open` in `durable.rs` (they create the table's state from its manifest entry or none; a
    first attempt in `memtable.rs` needed `Durability`'s `uninstalled` and `capture` fields
    widened for the struct literal with `..Durability::default()`, E0451); `install_flush` in
    `durable.rs`, not `flush.rs` (it holds the manifest and `durability` mutexes and pushes
    `Uninstalled`; the table names "installs" for `durable.rs`), while `install_compaction`
    stays in `compact.rs` and `install_backfill` in `index_trees.rs` (each called with its own
    mutex held, sharing `install_edit`/`installed_locked`); `start_storage`,
    `storage_started`, `mark_task_dead`, `task_dead` in `flush.rs` (storage-work flags: the
    first gates durable flush installs); `corruption` in `compact.rs` (the map compactions
    fill); `trees` in `probe.rs` (an accessor of the published root).
  - **Placed beyond the table** (the lock or state that owns each): `with_merge_all_scan` →
    `read.rs` (the column scan's test switch); `block_format` → `read.rs` (what
    `SchemaSnapshot::new` derives); `type Handle` and `std_lock` → stay in the parent (shared by
    most children, own no state; children read a parent's private items without a visibility
    change); `entry_tree` → `durable.rs` (the manifest entry); `row_id`, `bound_key`,
    `walk_rows` → `read.rs`; `retry_after` → `flush.rs` (the backoff; `compact.rs` and
    `build.rs` use it too); `FlushStep` → `flush.rs`, `CompactStep` → `compact.rs`; `MemMerge`
    → `memtable.rs`; `LsmStatus`, `InstallHook`, `impl Debug for LsmAuthority` (prints
    `status()`) → `probe.rs`; `RowStorage`, `STORAGE_VAR`, `MemtableOverride`, `LSM_TINY_VAR`,
    `lsm_tiny` → `config.rs`; `DurableHook` → `env.rs`; `RETAINED_CAP` and `impl Gc` (prune
    and the retained bytes, the `retained` mutex) → `retained.rs`; the gated test block:
    `active_is_empty` → `memtable.rs`, `retained_len` → `retained.rs`. Methods beyond the table:
    every row of the table above except the trait impls.
  - **Split rule per type.** `LsmAuthority`: the first form (definition in the parent; no field
    changed). Second form (definition and `impl` blocks in a child, visibility widened only
    for readers in other files of the split): `MemWriter`, `MemRoot`, `Frozen` (memtable),
    `Uninstalled`, `FlushState`, `IdleMarks` (flush), `CompactionState` (compact),
    `Durability`, `Capture` (durable), `RetainedLog` (retained), `SchemaSnapshot`,
    `StorageView`, `LsmRowScan` (read), `LsmEnv` (env), `LsmConfig`, `MemtableOverride`
    (config), `MemMerge` (memtable). No field of `FlushState`, `CompactionState`, `Capture`,
    `MemMerge`, `MemtableOverride` or `LsmRowScan` changed.
  - **Visibility (65 keywords, each `private` → `pub(super)` = `crate::lsm`, the narrowest that
    reaches the parent; reader in another file of the split).** Types named by the parent's
    `struct LsmAuthority`: `MemWriter`, `Durability`, `FlushState`, `IdleMarks`,
    `CompactionState`, and `Uninstalled` (`durable.rs`). `MemWriter`'s `rows`, `logs`,
    `first_ts`, `first_wal`, `is_empty`, `keys`, `trees`: `apply.rs`. `MemRoot`'s `rows`
    (`colscan.rs`), `logs` (`apply.rs`, `flush.rs`), `bytes` (`apply.rs`), `first_ts`
    (`probe.rs`), `first_wal` (`read.rs`), `keys` (`probe.rs`), `has_entries` (`flush.rs`).
    `Frozen`'s `mem` (`colscan.rs`), `schema`, `freeze_ts`, `next_sequence`, `live_bytes`,
    `freeze_wal`, `token` (`durable.rs`). `Sources`' `row_mems`, `key_mems`, `log_mems`:
    `read.rs`. `LsmAuthority::load` (`compact.rs` first; every child that reads the root),
    `fresh_writer`, `publish_mem` (`apply.rs`), `mem_root`, `freeze_locked` (`apply.rs`,
    `durable.rs`); `Uninstalled`'s `freeze_ts`, `runs`, `run`:
    `durable.rs`; `IdleMarks.explicit`: `compact.rs`; `Durability.component`: `compact.rs`,
    `read.rs`, `probe.rs`; `Durability.uninstalled`: `tests.rs`; `RetainedLog`'s `popped_cum`,
    `moved` (the latter `cfg(test)`): `tests.rs`; `compaction_state`: `tests.rs`;
    `group_bounds`: `flush.rs`; `LsmConfig::compaction`: `compact.rs`, `index_trees.rs`;
    `entry_tree`: `compact.rs`; `allocate`, `retire`: `compact.rs`, `flush.rs`,
    `index_trees.rs`; `install_edit`, `installed_locked`: `compact.rs`, `index_trees.rs`; `install_flush`: `flush.rs`; `LsmEnv::make_durable`:
    `flush.rs`; `LsmEnv::open_run`: `compact.rs`, `durable.rs`, `index_trees.rs`;
    `flush_locked`, `mark_flushed`: `durable.rs`; `tree_activity`, `tree_traffic`,
    `tuning_options`: `compact.rs` (`tuning_options` also `index_trees.rs`);
    `index_list`: `durable.rs`; `index_trees`: `durable.rs`, `flush.rs`; `index_building`: `compact.rs`;
    `memtables_of`: `read.rs`; `SchemaSnapshot::new`: `apply.rs`, `durable.rs`; `row_id`:
    `colscan.rs` (its existing `use super::{Handle, LsmRoot, row_id}`, unchanged). Plus nine
    globs (below). The script lists all 65 and the globs; no `pub(crate)` or `pub` was added.
  - **Globs (interpretation).** `pub use config::*` and `pub use probe::*` (children with `pub`
    items: `RowStorage`, `LsmConfig`, …; `LsmStatus`); `pub(crate) use` for `compact`, `env`,
    `flush`, `memtable`, `read`, `retained` (their widest items are `pub(crate)`: a `pub use`
    draws rustc's "glob import doesn't reexport anything with visibility `pub`", an error under
    `-D warnings`, and a private `use` would break `crate::lsm::LsmEnv` and the like outside
    `lsm`); a private `use durable::*` (only `pub(super)` items); **no glob** for `apply.rs` and
    `index_trees.rs`, which hold only `impl` blocks (a glob there is an unused import).
  - **Intra-split imports (54)**, as printed: the nine globs; `use super::{…}` per child, each
    name "as in the source" (`rizzdb_txn::lsm::X`, `Publisher`, `Sources`, `Tokened` →
    `rizzdb_txn::lsm::publish::X`): `apply.rs` `LsmAuthority`, `MemWriter`, `SchemaSnapshot`,
    `std_lock`; `compact.rs` `LsmAuthority`, `entry_tree`, `retry_after`, `std_lock`;
    `durable.rs` `FlushState`, `Frozen`, `Handle`, `LsmAuthority`, `LsmConfig`, `LsmEnv`,
    `LsmRoot`, `MemRoot`, `MemWriter`, `Publisher`, `RETAINED_CAP`, `RetainedLog`,
    `SchemaSnapshot`, `Uninstalled`, `block_format`, `std_lock`; `env.rs` `Handle`, and
    `LsmConfig` under `#[cfg(all(test, not(loom)))]` (only `LsmEnv::new`, a test constructor,
    names it); `flush.rs` `LsmAuthority`, `LsmRoot`, `std_lock`; `index_trees.rs`
    `LsmAuthority`, `std_lock`; `memtable.rs` `LsmAuthority`, `SchemaSnapshot`, `Sources`,
    `Tokened`, and `LsmEnv` under `#[cfg(doc)]` (the doc link `LsmEnv::wal_position` on
    `Frozen.freeze_wal`); `probe.rs` `LsmAuthority`, `LsmConfig`, `LsmRoot`, `std_lock`;
    `read.rs` `LsmAuthority`, `LsmRoot`, `colscan` (the module, for the moved `colscan::…`
    paths), `std_lock`; `retained.rs` `LsmAuthority`. Each child imports every other name from
    the path the parent imported it from (`crate::sync::{AtomicBool, AtomicU64, Mutex,
    Ordering}`, the loom shims, wherever they were used).
  - **Narrowed `cfg` on imports.** In `probe.rs`, `rizzdb_core::{Row, RowId}` and
    `crate::table::ApplySink` under `#[cfg(feature = "testing")]`: only `TableProbe::latest`
    (gated) uses them, and it calls `self.applied_through()`, an `ApplySink` method (hazard 3:
    without the import it does not compile; no inherent method of that name exists). The
    parent keeps under `#[cfg(all(test, not(loom)))]` the imports `tests.rs` and
    `colscan_tests.rs` read through `use super::*` (`Bound`, `ColumnId`, `Result`, `Row`,
    `RowId`, `Timestamp`, `Value`, `MutationOp` (gated before), `LsmEntry`, `LsmTree`,
    `Checkpointer`, `Vfs`, `Applied`, `ComponentEdit`, `ComponentFiles`, `TableComponent`,
    `lock_manifest`, `WORK_BOUND`, `Ordering`, `ApplySink`, `DurableComponent`, `Gc`,
    `Projection`, `TableProbe`, `TableReader`), each from its old path; no test file changed.
    `crate::locks::LockClass` under `#[cfg(doc)]` for the module docs' `LockClass::Lsm` (with
    `--document-private-items` the crate's rustdoc warnings are 7 before and after, none in
    `lsm`).
  - **Hazards checked.** (1) Match patterns: no arm in the eleven files has a bare constant as
    its pattern (searched; the paths are `Tree::Rows`, `RunValue::Owner(…)`, …), and clippy
    with `-D warnings` is clean in every configuration (no unreachable-pattern or unused-variable
    warning). (2) Doc-link names: `LsmEnv` in `memtable.rs`, `LockClass` in the parent (above).
    (3) Trait methods: none of the trait methods implemented here (`ApplySink`, `TableReader`,
    `Gc`, `DurableComponent`, `TableProbe`, `ChunkSource`) shares a name with an inherent
    method of `LsmAuthority` (compared name by name), so a missing trait import is a compile
    error, never a silent switch; the one cross-file trait call is `applied_through` above.
    The `cfg(feature = "testing")` gates on items (`with_merge_all_scan`, `InstallHook`, the
    hook fields and setters, `sequence_allocated`, `latest`, the flush and install hooks
    inside the bodies) moved with their items; the script checked the module attributes.
  - **ADRs citing `lsm.rs` (`grep docs/adr/`):** 0029 (`lsm.rs:2617`, the apply step;
    `lsm.rs:2285`, the read from one root) and 0036 (`crates/rizzdb-txn/src/lsm.rs:2208`, the
    install), each a dated one-line note in the split's commit (printed as the non-`.rs` diff).
  - **Test names.** `cargo nextest list --workspace` before (`a205156`) and after: 1 335 lines,
    identical (`diff` empty). `.config/nextest.toml`'s four `lsm::tests::…` paths unchanged
    and valid; no test file edited; no new test file, so `count-lines.sh`'s lists are
    unchanged and resolve (its completeness check passes).
  - **Line count** (`count-lines.sh`, production / support / test, `rizzdb-txn`): before
    (`a205156`) 22 023 / 1 674 / 38 281, after (`ee4f204`) 22 176 / 1 674 / 38 281; total
    57 357 → 57 510 production. The +153 (code lines of `lsm.rs` and its eleven children, 3 113
    → 3 266): +113 import lines (100 `use` lines, the nine globs among them, and 13 more
    `#[cfg]` attributes on imports, 9 in the parent's test-gated block and 4 in children), +11 `mod`
    lines, +17 for the repeated `impl` headers and braces (seven more `impl LsmAuthority`
    blocks, one more gated block with its `cfg`), +12 from rustfmt re-wrapping signatures that
    `pub(super)` made longer than 100 columns (`flush.rs` 5, `durable.rs` 4, `compact.rs` 3;
    counted by removing `pub(super) ` and re-running rustfmt). Module docs are comment lines
    (0). Estimate was +250.
  - **Checks, local only** (on `ee4f204`'s tree): fmt; clippy `--all-targets`, `--lib --bins`,
    `--all-targets --release` with `-D warnings`; `check-disallowed.sh`; `cargo nextest run
    --workspace --profile ci --no-fail-fast` (1 279 run, all passed); both documentation builds with `-D
    warnings`; `cargo test --doc --workspace` (passed); the loom command of `AGENTS.md` (43:
    `rizzdb-lsm` 3, `rizzdb-txn` 40, `-D warnings`); `cargo nextest run --no-fail-fast -p
    rizzdb-txn` (637 of 637 passed); `-E 'binary(crash_loop)'` (10 of 10, the pinned-seed crash loops among them); `RIZZDB_LSM_TINY=1 cargo
    nextest run --no-fail-fast -p rizzdb-txn` (637 of 637 passed); `check-bench-plain.sh`
    (ok, 11 commands).
  - **Crash campaign** `scripts/crash-campaign.sh 3200` on `ee4f204`, `summary.txt`:
    ```text
    crash campaign: seeds 3200-3249 x storage {reference lsm column} x async {0 50} %, --rows 300 --iterations 2, backups on, per-run limit 600 s
    binary: rizzdb-experiment, profile release-checked, commit ee4f204bfed55f894f104db6e3d1a0d99d468e0f
    status: complete
    runs: 300, passed: 300, failed: 0, elapsed: 429 s
    ```

- **2026-11-27, item 5 (M2: the column scan → `rizzdb_lsm::colscan`), resumed after a container
  restart.** The first agent pushed `0bab2ae` (C1), `76cf20b` (C2's `Send` pin), `9aa3724`
  (C2) and `929b74d` (C3), and left C4 uncommitted in the tree (`lsm/colscan.rs`,
  `colscan/merge_all.rs`, `lsm/read.rs`) with its pins running when the container died; no pin
  result, note or log entry of it survives. The second agent (these notes) read the four
  commits against the spec's rows, read the uncommitted diff as untrusted work in progress,
  and **re-ran every pin itself: no result of C1–C3 is inherited.** Pins, in each of the
  default, `RIZZDB_LSM_TINY=1` and `RIZZDB_STORAGE=column` configurations, default nextest
  profile: (a) `cargo nextest run --workspace --no-fail-fast -E 'test(scan_equals_merge_all) |
  test(column_engine_matches_model_on_3k_histories) |
  test(cold_column_table_fits_the_cache_at_encoded_size) | binary(column_scan) |
  binary(column_tables) | test(/lsm::tests::colscan_tests::/)'` — 51 tests: `rizzdb-txn`'s
  `lsm::tests::colscan_tests` 32 (`scan_equals_merge_all` among them), `tests/column_scan.rs`
  6, `tests/column_tables.rs` 11, `tests/differential.rs` 1
  (`column_engine_matches_model_on_3k_histories`), `rizzdb-lsm`'s `tests/row_groups.rs` 1
  (`cold_column_table_fits_the_cache_at_encoded_size`); (b) `cargo nextest run --no-fail-fast
  -p rizzdb-query --test differential` — 7 tests.
  - **Baseline at `929b74d` (C1–C3, the C4 diff reverse-applied with `git apply -R` and
    re-applied after, byte-identical):** (a) 51/51 passed and (b) 7/7 passed in each of the
    three configurations. So C1–C3 as pushed are green.
  - **C1, `0bab2ae`** (read; matches the spec's row). `scan_stats.rs` is `git mv`ed to
    `crates/rizzdb-lsm/src/scan_stats.rs` (`pub mod scan_stats;` in `rizzdb-lsm`); `rizzdb-txn`
    drops `mod scan_stats` and re-exports `pub use rizzdb_lsm::scan_stats::{ScanStats,
    capture_scan_stats}` at the old paths; `StorageCounters.scan` names
    `rizzdb_lsm::scan_stats::ScanCounters`; `ScanCounters`, `add`, `snapshot` `pub(crate)` →
    `pub` (`snapshot` gains the doc comment `missing_docs` requires); the module docs' and
    `ScanCounters`' intra-doc links to `crate::BatchStream` and `crate::LsmStats::scan` (twice)
    become code spans. `LsmStats` keeps its stream counters. Trailer rewrites
    `crate::scan_stats::=rizzdb_lsm::scan_stats::@crates/rizzdb-txn/src/**` and
    `rizzdb_txn::scan_stats::=rizzdb_lsm::scan_stats::@crates/rizzdb-txn/src/**`.
    `scripts/check-move.py 0bab2ae` (the committed version, last changed in `b650b14`): **NOT
    A MOVE, 7 differences, as the spec expects of "a cut with a move inside"**: block map 4
    blocks (`scan_stats.rs:1-1`, `5-128` (14 items), `136-150` (2), `157-219` (4), each to the
    same lines of the new file, the last one line lower); the differences are exactly the
    reworded `ScanCounters` doc (counted as a removed and an added item), `snapshot`'s new doc
    (the same), `add` widened to `pub`, `mod scan_stats` → `pub`, and one hard note:
    `scan_stats.rs` holds a `macro_rules!`, so the script treats it as an unchecked split
    source (the file moved whole, in order, by the block map). Module docs printed: the three
    reworded `//!` lines. The two `pub use` print "as in the source".
  - **The `Send` pin, `76cf20b`** (read): a `const _` block with `assert_send::<LsmColumnScan>()`
    and, under `testing`, `::<MergeAllScan>()`, added before C2 as the spec asks.
  - **C2, `9aa3724`** (read; matches the row). `ColumnScanInput { hold: Box<dyn Send>, mems:
    Vec<DeltaRoot>, version: Arc<Version> }` (`std::sync::Arc`); `LsmColumnScan::new`,
    `LsmColumnScan::merge_all` and `MergeAllScan::new` take it instead of
    `crate::sync::Arc<LsmRoot>`. `LsmRoot::column_scan_input(root)` (an associated function in
    `lsm/memtable.rs`; the loom switch's `Arc` is not a receiver type) builds it: the root's
    `Arc` as the hold; `mems` = `root.mem.rows`, then `root.frozen`'s `mem.rows` in the
    `frozen` order, which is exactly the chain the scan iterated before (active, then frozen
    newest first); `version` = `root.version.clone()` (`Sources::version` is a
    `std::sync::Arc<Version>`). The scans destructure the input; `_root` becomes `_hold`, still
    the first field of both scans, so it drops before the sources (fields drop in declaration
    order); `version.rows()` is called as before. **Clone accounting per scan:** before — one
    root load (`self.load()`), one `DeltaRoot` clone per memtable (made in the scan's loop), one
    `RunHandle` `Arc` clone per run; after — the same, with the `DeltaRoot` clones made in
    `column_scan_input` and moved into the sources (not cloned again), plus one `Arc<Version>`
    increment (the `version` local, released at the end of `new`), one `Box` for the hold and
    one `Vec` of the memtable roots. Nothing else; no source order changed.
  - **C3, `929b74d`** (read; matches the row). `ScanChunk { batch: Batch, examined_through:
    Option<RowId>, more: bool }` and `trait ColumnChunks { fn next_chunk(&mut self, max: usize)
    -> Result<ScanChunk>; }` in `colscan.rs`; both scans implement it in place of `ChunkedRead`
    with the same bodies (the `ReadChunk { fetched: Fetched::Columns(Batch { … }) }` literal
    becomes `ScanChunk { batch: Batch { … } }`). One generic adapter in `lsm/read.rs`, `struct
    ColumnRead<S: ColumnChunks>(S)`, implements `ChunkedRead` by wrapping `chunk.batch` in
    `Fetched::Columns` and copying `examined_through` and `more`; `TableReader::columns`
    (both branches) boxes `ColumnRead(scan)`. The scan's private `check_chunk_max` returns the
    same `Error::Unsupported { message: "a chunk of 0 items" }` as `crate::chunked::check_chunk_max`
    (compared). `ChunkedRead` is unchanged.
  - **C4, `27800a4`.** The inherited diff was read whole against the row and kept, with one doc
    line reworded (`ColumnScanStats::values_skipped`: "not decoded because the filter excluded
    their block, group or slice (zone maps or a constant slot)", after reading the four sites
    that add to it). What it does: the scan's private copies `type Handle =
    std::sync::Arc<RunHandle>` and `fn row_id(sequence: u64) -> RowId { RowId::new(sequence) }`
    (token-equal to the engine's in `lsm.rs` and `lsm/read.rs`, which stay: `row_id` is used
    by `read.rs` and by `colscan_tests.rs` through `use super::*`, so its `pub(super)` stays);
    `merge_all.rs` imports them from `super::` instead of `super::super::`; the `MERGE_ALL`
    thread-local, `with_merge_all` and `merge_all_forced` move unchanged (bodies token-equal)
    to `lsm/read.rs` beside the call site, private there (`with_merge_all_scan` calls the
    local `with_merge_all`; the thread-local's doc link reads `colscan::MergeAllScan`); `LsmColumnScan`, `MergeAllScan` (and its `pub use`),
    `ColumnScanStats` and its fields, `LsmColumnScan::new`, `LsmColumnScan::merge_all`,
    `MergeAllScan::new` become `pub`, and so do `ColumnScanInput`, `ScanChunk`, `ColumnChunks`
    and their fields (**interpretation:** the spec names three types; the other three are in
    the signatures of `pub` methods and the adapter's bound, so they must be at least as
    visible, or rustc's warn-by-default `private_interfaces` lint fires and they would not be nameable from
    `rizzdb-txn` after C5). Doc comments on every public item and field: `ColumnScanStats`'s
    four undocumented fields gain one each; `ColumnScanInput`, `LsmColumnScan` and
    `MergeAllScan` cite README invariants 1 (one root, one snapshot) and 6 (the hold keeps the
    runs). `ColumnScanStats::scan` is `rizzdb_lsm::scan_stats::ScanStats` (was
    `crate::ScanStats`, the same type re-exported). **Remaining `crate::` paths in the two
    scan files: none** (`grep`); `super::` paths: `merge_all.rs`'s `use super::{ColumnChunks,
    ColumnScanInput, ColumnScanStats, Handle, ScanChunk, check_chunk_max, corrupt, row_id,
    zone_of}` and the doc link `super::LsmColumnScan`, all items of `colscan.rs` that move with
    it. Every other path is `std`, `rizzdb_core` or `rizzdb_lsm`. Checks on the tree: fmt, clippy
    `--all-targets` and `--lib --bins` with `-D warnings` (the spec's pin "compile; the
    no-feature clippy"), `check-disallowed.sh`. Pins: (a) 51/51 and (b) 7/7 passed in each of
    the three configurations. `cargo nextest run --workspace --profile ci --no-fail-fast`:
    1 279 run, all passed. Test names (`cargo nextest list --workspace`): 1 335, the same
    count as at `ee4f204`; one of them, `scan_stats::tests::captures_nest_and_see_only_their_thread`,
    is `rizzdb-lsm`'s since C1 (it was `rizzdb-txn`'s).
  - **A doc cut before the move, `b08ed1a`** (not in the spec's table; doc text only). The
    first documentation build of C5's tree failed: the module docs link to the private `Fold`
    (``[`Fold`]``), fine while the module is private to `rizzdb-txn`, rejected by rustdoc
    (`private_intra_doc_links`, `-D warnings`) once it is the public `rizzdb_lsm::colscan`. The
    link became a code span, in place in `rizzdb-txn`, so that C5 stays a move. No other link
    of the two files is on public documentation.
  - **C5, `252808e`: the move.** `git mv` of `crates/rizzdb-txn/src/lsm/colscan.rs` →
    `crates/rizzdb-lsm/src/colscan.rs` and `lsm/colscan/merge_all.rs` →
    `crates/rizzdb-lsm/src/colscan/merge_all.rs` (its `#[cfg(feature = "testing")] mod
    merge_all;` line moves unchanged inside `colscan.rs`, so it is under `rizzdb-lsm`'s
    `testing`, which `rizzdb-txn`'s `testing` enables); `pub mod colscan;` in `rizzdb-lsm` with
    one added sentence in its crate docs; `rizzdb-txn` drops `mod colscan;`; its two import sites
    change path (`lsm/read.rs`: `use rizzdb_lsm::colscan;` and `use
    rizzdb_lsm::colscan::ColumnChunks;` in the `rizzdb_lsm` group, `colscan` leaves `use
    super::{…}`; `lsm/memtable.rs`: `use rizzdb_lsm::colscan::ColumnScanInput;`). In the moved
    files `rizzdb_lsm::` → `crate::` (13 + 8 text occurrences, one of them in a comment), nothing
    else. Non-`.rs`: `count-lines.sh`'s support list follows `merge_all.rs` (`--self-test`
    ok); the README crate table's `rizzdb-lsm` row and `rizzdb-lsm`'s `Cargo.toml` description
    name the scan; ADR 0034 a dated note (its Context cites the old path; no other ADR cites
    the file). `.config/nextest.toml` names `lsm::tests::colscan_tests::scan_equals_merge_all`,
    still valid (`colscan_tests.rs` stays in `rizzdb-txn`).
  - **Incident (2026-11-27).** The staged move was pushed inside the tools agent's script commit
    `a75db17` (a shared index), reverted by the coordinator's `93316fc` and re-committed alone
    as `252808e`.
  - **`scripts/check-move.py 252808e`, the committed version of `fd2836e`** (the fixed script;
    the older `b650b14` version gave NOT A MOVE with the one difference "`mod colscan` widened to
    `pub`", and it has no allowance trailer): **MOVE (.rs only); 4 other files to read**
    (2.7 s), no command-line flag. Before the commit, the trailers were tried on trial
    `git commit-tree` objects of the same tree (on no branch): with the rewrites scoped by the old path the
    fixed script rejects them; with no `rizzdb_lsm::` rewrite 16 items differ; with no allowance
    the two names below fail the ceiling. Trailers: `Move-Rewrites:
    rizzdb_lsm::=crate::@crates/rizzdb-lsm/src/colscan.rs` (13 in the text, 62 resolved paths),
    `rizzdb_lsm::=crate::@crates/rizzdb-lsm/src/colscan/*` (8, 27),
    `super::colscan::=rizzdb_lsm::colscan::@crates/rizzdb-txn/src/lsm/*` (2, 3),
    `rizzdb_txn::lsm::colscan::=rizzdb_lsm::colscan::` (0, 270); `Move-Allow-Pub: colscan,
    MergeAllScan`. **Interpretations:** (1) the first two rewrites are scoped by the new path:
    scoped by the old path, the fixed script's rewrite validation rejects them ("`crate::` is not
    where the items of `rizzdb_lsm` went"), and without them the 16 items that spell
    `rizzdb_lsm::` differ by token. (2) The two allowances are what the spec makes public: `pub
    mod colscan` is the new module the spec names; `MergeAllScan`'s `pub use` (made `pub` in C4)
    was reachable only inside `rizzdb-txn` under the private `mod colscan` and is now public
    (under `testing`). The other `pub` types of C4 are not reported (their keywords do not
    change in C5). Block map (2): `lsm/colscan.rs:1-1646` → `rizzdb-lsm/src/colscan.rs:1-1646`
    (100 items), `colscan/merge_all.rs:1-562` → `colscan/merge_all.rs:1-562` (25). Rustfmt
    fallback 0, impl headers 0, intra-split imports 0. Visibility (2): `pub use
    merge_all::MergeAllScan`, `mod colscan` private → `pub`. Modules (2): `mod merge_all`
    replaces itself; `mod colscan` (`rizzdb-lsm/src/lib.rs:15`) replaces `rizzdb-txn/src/lsm.rs:62`.
    Module docs (3): the crate-doc sentence. `Cargo.toml` changes 0 (the description is
    printed with the non-`.rs` diff: README, `rizzdb-lsm/Cargo.toml`, ADR 0034,
    `count-lines.sh`). **MIR check (`scripts/check-mir.sh`): pending the tool** (being finished
    by the tools agent); item 5 is `Implemented`, not ready for `Reviewed` before it passes.
  - **Checks on C5's tree, local only.** Pins: (a) 51/51 and (b) 7/7 passed in each of the
    three configurations. `cargo nextest run --workspace --profile ci --no-fail-fast`: 1 279 run, 1 278 passed;
    `eshop_paced_analytics_skips_above_its_capacity` (the known load-sensitive test) failed
    once and passed alone. Release clippy `--all-targets -D warnings`: clean. Doctests: passed.
    The loom command of `AGENTS.md` (`-D warnings`): 43 (`rizzdb-lsm` 3, `rizzdb-txn` 40), all
    passed. `check-bench-plain.sh`: ok (11 commands). `cargo tree -e features,no-dev
    --workspace --target all | grep -c 'testing\|verify'`: 0. `cargo nextest list --workspace`:
    1 335 names, identical to the list on C4's tree (`diff` empty). **Interpretation:** the
    list was compared with C4's, not built at `9f4a120` (no extra target directory); C1 is the
    one commit of the item that moved a test (`scan_stats::tests::captures_nest_and_see_only_their_thread`,
    `rizzdb-txn` → `rizzdb-lsm`), and the count is 1 335 at `ee4f204` and after C5. These ran on
    C5's tree before the doc cut; after it, fmt, both clippy runs, `check-disallowed.sh` and
    both documentation builds with `-D warnings` (both passed).
  - **Line count** (`count-lines.sh`, production / support / test, total). `9f4a120` (before
    item 5) 57 510 / 2 821 / 68 771; C1 `0bab2ae` 57 510 (`scan_stats.rs` 120 production and 26
    test lines leave `rizzdb-txn` for `rizzdb-lsm`); the `Send` pin `76cf20b` 57 516 (+6); C2
    `9aa3724` 57 538 / 2 826 (+22, +5 support: `ColumnScanInput` with its docs and
    `column_scan_input`, the destructuring in both scans); C3 `929b74d` 57 565 / 2 827 (+27,
    +1: `ScanChunk`, `ColumnChunks`, `check_chunk_max`, `ColumnRead` and its impl); C4 `27800a4`
    57 568 (+3: the `Handle` and `row_id` copies, the moved thread-local, the field docs are
    comments); C5 57 569 (+1: `pub mod colscan` in, `mod colscan` out, one more import line).
    **Production +59 for the item** (estimate +80); tests 0 net; support +6. Per crate after C5:
    `rizzdb-lsm` 10 797 / 474 / 8 049, `rizzdb-txn` 20 791 / 1 206 / 38 255 (the scan's 1 324
    production and `merge_all.rs`'s 474 support lines moved).
- **2026-11-27, item 1 follow-up: the `ultra` review's script findings fixed (`fd2836e`) and
  `scripts/check-mir.sh` (`645c4f9`).** Resumed after a container restart on 2026-11-27 from the
  files on disk only. Inherited and **kept** after reading and re-running: the uncommitted
  `check-move.py` and fixture edits (most rules present, 83 of 85 fixtures passing; fixed here:
  the resolver took a `use super::*` / `pub use child::*` cycle for a definition, which made
  `83f3d95`, `7d351ec` and `ee4f204` fail with 81, 43 and 43 spurious rebindings; impl methods
  counted as module names; a closure bound by `let`, an enum's own variants and a block's own
  `use` taken for outside names; `crate::` left unresolved after a `rizzdb_column::=crate::m::`
  rewrite; `--allow-pub` alone still passed) and the draft `check_mir.py` (method sound; fixed
  here: a shared target directory under changing `RUSTC_BOOTSTRAP` gave a spurious "can't find
  crate for `rizzdb_log`" in `f09c316`'s `testing` build, and the `file!()`, `line!()` and
  `module_path!()` strings of the fold's tests differed). **Discarded:** the draft's verdicts
  (taken with the faulty resolver and the shared target directory) and the scratch
  `adv/keep10d.py` (it de-indented the cases and so tested a no-op).
- **Incident.** `a75db17` carried another agent's staged move (the shared index); reverted by
  `93316fc`; the script change re-committed alone as `fd2836e`. Commits since use a private index.
- **`check-move.py` (`fd2836e`).** Per finding of the review table: (1) rebinding: every path head
  of a matched item (paths, bare upper-case names, called names; not its own bindings) is
  resolved in the old and new scope, definitions and explicit imports before globs, glob cycles
  not cached; a different path, a definite path now only through an outside glob, or no
  resolution fails; (2) destination files reachable through `mod` lines, effective `cfg` equal,
  a `mod` line moved over a retained item and any dropped `mod` line fail; (3) in-place `use`
  visibility printed and checked; (4) the old path of a moved item must not name another item;
  (5) the comma of a one-element tuple is kept (**the spec's rule-table row "a `,` before `)`,
  `]` or `}` removed" is corrected here: except the comma of a one-element tuple**); (6)
  rewrites validated and counted, zero applications fail; (7) `MOVE (.rs only); N other files to
  read`, `Cargo.toml` changes listed, toolchain, cargo and rustfmt configuration and `include!`d
  files fail; (8) a constant pattern that stops resolving is named; (9) effective reach for kept
  re-exports; (11) a new visible `mod` line is held to the ceiling, allowances only by a
  `Move-Allow-Pub:` trailer (a `--allow-pub` the trailer lacks fails), the self-test copies
  `rust-toolchain.toml`. 90 fixtures (85 inherited, 5 added here), about 10 s.
- **Fixtures of the review (committed script `b683784`'s version → fixed):** import removed,
  glob supplies → MOVE → fail; inner import removed, `super::*` supplies → MOVE → fail; import
  added over a glob → fail → fail; moved into a file whose `use` differs → MOVE → fail; moved
  beside a private fn of the called name → MOVE → fail; orphan destination, orphan test file,
  tests file renamed to non-`.rs` → MOVE → fail; destination behind a `cfg` `mod` line, `mod`
  line moved over an item, `mod` line dropped with its file changed → MOVE → fail; `use` made
  `pub` in place → MOVE → fail; same-named items exchanged, two files swap contents → MOVE →
  fail; `(1,)` → `(1)` moved and in place → MOVE → fail; a one-argument call's comma → MOVE →
  MOVE (no fallback); rewrite `u32::=u64::`, rewrite to an unrelated place, rewrite applied zero
  times → MOVE → fail; rewrite inside a comment → MOVE → MOVE; non-`.rs` files → MOVE → `MOVE
  (.rs only); 2 other files`; `include!`d file, `.cargo/config.toml`, `rust-toolchain.toml`,
  `rustfmt.toml` → MOVE → fail; constant pattern loses its import → MOVE → fail; kept re-export
  of a private module → MOVE → fail; new `pub mod` → MOVE → fail; new `pub mod` with
  `--allow-pub` only → MOVE → fail; with the trailer → MOVE → MOVE. The mutant fixtures (split
  ceiling, glob no scope had, other item in the split, `mod` line with attributes, `mod`
  widened, doc comment, char literal, field visibility, inner attribute, merge commit, missing
  rustfmt, non-`.rs` diff printed) give the same result on both. The review's adversarial cases
  (`rev13/adv.py`, `adv2.py`, 72) re-run on the fixed script: none prints MOVE for a behaviour
  change except the default feature in `Cargo.toml`, which now ends in `MOVE (.rs only); 1 other
  files to read` with the change listed (by design).
- **Mutants.** The review: 16 of 59 survived. After the fix: 89 mutants (each `fail` site
  disabled, and 59 rule substitutions: the review's that still apply and one per new rule);
  first run 7 survivors, each given a fixture (a char escape `'\n'` → `'\t'`; a widened item
  retained in a split root; a one-argument call's comma without the fallback; sibling imports
  through the parent's globs; a glob name that now names another item; the `Cargo.toml` list);
  final run **1 survivor**, "impl header key without the tokens `cfg` and `test`", equivalent
  (no two real headers differ only in those words; "header key without its attributes" is
  killed). Zero for the rules of the spec's table.
- **Real history with the fixed script:** `83f3d95`, `7d351ec`, `ee4f204` MOVE (verdict now
  `MOVE (.rs only); 1, 1, 2 other files to read`: the ADR notes); `0c2c729` MOVE (4 more
  visibility lines: the 2 `use` lines of `memtable/sync.rs` changed in place, 2 names each);
  `f09c316` NOT A MOVE with exactly one difference, "new `pub mod memtable` is visible beyond
  `rizzdb_lsm`" (everything else as before, plus rewrite counts and "as in the source" notes):
  **accepted for an already-pushed commit; verified by the review's independent proof**;
  `9867e73` (23), `503c3b3` (87), `c1b803d` (51, was 49) NOT A MOVE. Moves since: `252808e`
  (column scan) MOVE (.rs only, 4 other files); `29ab08f` (`index.rs` split) MOVE (.rs only, 2).
- **`check-mir.sh` (`645c4f9`): method.** Commit and parent in two worktrees under `--work` (or a
  `mktemp -d`), removed at the end; the packages of the changed files (a package the commit
  deletes is built on the parent side only and compared as part of the union); each built with
  `RUSTC_BOOTSTRAP=<crate> cargo rustc --locked -p <pkg> --lib <config> -- -Zunpretty=mir
  -Zmir-include-spans=off -Ztrim-diagnostic-paths=no` (the pinned 1.99.1; `RUSTC_BOOTSTRAP`
  scoped to the one crate; plain stable `--emit=mir` was tried and trims paths, so a module
  change is invisible) in dev, `--profile test`, `--release`, `--features testing`; one target
  directory per side and crate. Normalised, each a location: impl spans → the block's header
  text; closure spans; test descriptors' file, line and column, and the harness's test list;
  the injected `test` crate's path; other spans; allocation ids by first use; local paths
  crate-qualified; re-export paths → definition paths (resolved in the source tree); old
  definition paths → new by the inferred map (same path; under the parent's new path; by an
  absolute `Move-Rewrites:`; the one new item of that name and kind; among several the
  token-equal one), printed, an unmatched or ambiguous old item fails; impl methods matched by
  their path below the module; location strings (`file!()`, `line!()` in assertion messages,
  `module_path!()`), with a compiled format template's piece-length bytes and array lengths.
  Self-test: 21 cases (4 EQUAL, 17 must fail, among them a method call that resolves through
  another trait, which `check-move.py` cannot see), about 20 s, run by `check-scripts.sh`.
- **`check-mir.sh` verdicts** (4 configurations, 4 cores shared with other work): `ee4f204`
  **EQUAL** (14 533 items, 1 crate; 297 s, 8 builds, 3.1 GB of target directories, removed);
  `83f3d95` EQUAL (6 276 items; 166 s, 1.5 GB); `7d351ec` EQUAL (7 027 items; 141 s, 1.2 GB);
  `f09c316` EQUAL (21 052 items in 4 crates: `rizzdb-column` and `rizzdb-lsm` as a union, the
  `rizzdb-lsm` test tree, `rizzdb-txn`; 303 s, 22 builds, 5.9 GB); `9867e73` NOT EQUAL (89
  differences, 83 s); `503c3b3` NOT EQUAL (387, 194 s). First real use, the column-scan move
  `252808e`: **NOT EQUAL in `release` only**, 14 bodies of `rizzdb_lsm::colscan` that differ by
  inlined scopes (the MIR inliner now sees callees of the same crate); dev, test and `testing`
  equal; `release` with `--no-mir-inline` (`-Zinline-mir=no`) EQUAL (4 394 items, 2 crates;
  351 s and 83 s, 4.6 GB). Whether a move between crates is accepted with `release` compared
  without MIR inlining is for the coordinator. `29ab08f` (`index.rs` split) EQUAL (13 771
  items; 247 s, 3.1 GB).
- **Remaining limits and their cover.** `check-move.py`: method calls and trait scope,
  lower-case names that are not called, block-scoped shadowing, names through globs of other
  crates, macro-generated items → `check-mir.sh`. `check-mir.sh`: comments, docs, visibility,
  `use` lines as such, attributes without codegen effect, item order, configurations not built
  (`loom`, other features, benches, examples), a string naming another `.rs` file of the tree
  (masked as a location) → `check-move.py` and the reviewer; a bare `line!()` number that
  moves is reported, not passed (conservative).
- **2026-11-27, item 6 (`29ab08f` production, then the test modules): the split of
  `rizzdb-txn/src/index.rs` by ownership.** Two split commits. The production commit was
  generated by a script from the file at `a69b918` (line ranges per item and per method; each
  child's import block from the parent's `use` lines by the names it uses, every trait of the
  parent's imports in every file at first), then `cargo fmt`; every visibility keyword was
  added in answer to a compiler error (E0603/E0616/E0624/E0451, and one `private_interfaces`
  warning), none speculatively; every unused import (traits included) was removed in answer to
  the compiler's warnings in five configurations (`--lib`; `--lib --features testing`;
  `--all-targets`; `--all-targets --release`; the loom lib-test build with `-D warnings`), so a
  trait is in scope in a file exactly where one of its methods is called there.
  - **Commit 1, `29ab08f`. `scripts/check-move.py 29ab08f` (the script as committed in
    `fd2836e`, the version on `main`): MOVE (.rs only); 2 other files to read (2.2 s)**, no
    flag, no `Move-Rewrites:` or `Move-Allow-Pub:` trailer (no path needed a rewrite; no name
    widens past `crate::index`). Rustfmt fallback 0. Before the commit, the same tree was
    checked as a trial `git commit-tree` object on no branch (MOVE, the same lists).
  - **Files and items (from the block map, 20 blocks, 142 items):** `index/root.rs` 10
    (`PositionRoot` and its `impl`, `IndexRoot`, `impl Default`, `impl IndexRoot`,
    `position_mut`; `insert_bit`, `remove_bit`); `codes.rs` 24 (`VALUE_PAGE`, `ValueCodes`,
    `value_heap`, `Codes`, `value_hash`, `impl ValueCodes`, `NONE`, `UNKNOWN`, `PAGE`,
    `LatestValues`, `impl LatestValues`, members counted); `shared.rs` 11 (`impl HasLower for
    IndexRoot`, `PruneHook`, `IndexShared` and its `impl`, `IndexStats`, `Indexes`);
    `writer.rs` 45 (`IndexWriter`, `PositionState`, the `impl IndexWriter` block without
    `install_prune` and `finish`, `LoadedIndexWriter` and its `cfg_attr` `impl`,
    `ROW_CHECK_VALUES`, `SettlePath`, `Settled`, `impl SyncWriter for IndexWriter`);
    `writer/prune.rs` 8 (`PRUNE_INSTALL_CONTAINERS`, `PRUNE_TRIGGER_MIN`, `PruneCursor`,
    `InRow`, `select_batch`, `Installed`, and `install_prune`, `finish` under a repeated `impl
    IndexWriter` header); `keep.rs` 3 (`RowKeeps`, `Keeps`, `row_keeps_bounded`);
    `maintain.rs` 13 (`IndexBuild`, its gated `impl` with `for_tests`, `impl SyncBuild for
    IndexBuild`, the `impl EngineInner` block of `maintain_index`, `prune_indexes`,
    `prune_index`, `prune_position`, `request_rebuild`, `set_index_prune_hook`,
    `index_states`, `index_state`); `read.rs` 16 (`facets`, `first_missing`, `merge_by_id`,
    `merge_batch`, the `impl Txn<'_>` block); `check.rs` 12 (the gated `impl
    LoadedIndexWriter` with `image`, `check_rules`, `writer_image_at`, `set_code_limit`;
    `WriterImage`; the gated `impl IndexWriter` with `image`; `impl IndexWriter` with the
    `testing`-gated `image_at`; the gated `impl IndexWriter` with `check_rules`,
    `check_rules_at`; `exact_root`; `exact_root_codes`; the `impl EngineInner` block holding
    `check_bitmap_index_fresh`, whole). The parent keeps the module docs, `bump`, the nine `mod`
    lines and globs, and the two inline test modules (moved by commit 2).
  - **Impl headers (20)**, all "moved": divided is only `impl IndexWriter` (745), whose
    `install_prune` and `finish` are in `writer/prune.rs` under the same header; every other
    block moved whole, attributes included (`#[cfg(all(test, not(loom)))]` on the three gated
    blocks in `check.rs` and on `impl IndexBuild`; `#[cfg_attr(any(not(test), loom),
    allow(dead_code))]` on `impl LoadedIndexWriter`).
  - **Placed beyond the table, or read from it** (for the reviewer): `PRUNE_INSTALL_CONTAINERS`,
    `PRUNE_TRIGGER_MIN`, `InRow`, `Installed` and `finish` (only `install_prune` calls it) →
    `writer/prune.rs` (the prune's bounds, cursor and result); `insert_bit`, `remove_bit` →
    `root.rs` (they write a position's bitmap map; 29c's feature list groups "the bit mutator
    (`insert_bit` with `position_mut`)" with the roots); `PruneHook` → `shared.rs` (the type of
    `IndexShared.prune_hook`); `ROW_CHECK_VALUES`, `SettlePath`, `Settled` → `writer.rs`
    (`debug_check_row` and the settle); `facets`, `merge_by_id` → `read.rs`; `bump` stays in
    the parent (used by `writer.rs`, `prune.rs`, `maintain.rs`; children read a parent's
    private item without a visibility change). **Read from the table:** `impl HasLower` is in
    `shared.rs` as the table says, not beside `IndexRoot` in `root.rs`; the gated `impl
    LoadedIndexWriter` (images, rule checks, `set_code_limit`) is in `check.rs` with the
    `IndexWriter` image and rule blocks; "`check_bitmap_index_fresh`'s comparison part as it
    is today" is read as its whole `impl EngineInner` block (the source's second one, at 2052,
    which holds only it), moved unchanged; the third `impl IndexWriter` block (1725, ungated,
    holding the `testing`-gated `image_at`) is in `check.rs` with its header.
  - **Split rule.** Second form for every type that has one: `IndexWriter`, `PositionState`,
    `LoadedIndexWriter` (writer), `IndexShared` (shared), `IndexRoot`, `PositionRoot` (root),
    `ValueCodes`, `LatestValues` (codes), `PruneCursor`, `InRow`, `Installed` (prune),
    `Keeps` (keep), `IndexBuild` (maintain). Their inherent `impl` blocks of images and rule
    checks are in `check.rs`, and `install_prune` in `writer/prune.rs` (a descendant of
    `writer`, so it reads `IndexWriter`'s private items without a visibility change).
  - **Visibility (29 keywords; reader in another file of the split):** `ValueCodes.limit`
    → `pub(super)`: `writer.rs` (`code_limit`, `from_loaded`), `check.rs`
    (`set_code_limit`); `PAGE`, `LatestValues.pages`: `check.rs`
    (`check_bitmap_index_fresh`); `insert_bit`: `writer.rs`, `check.rs` (`exact_root_codes`),
    `tests`; `remove_bit`: `writer.rs`; `IndexShared.prune_hook` (`testing`): `maintain.rs`;
    `IndexBuild`'s `shared`, `stats`, `limit`: `check.rs` (a struct literal);
    `IndexWriter.root`, `.positions`: `check.rs`, `tests`; `IndexWriter.stats`: `loom_tests`;
    `IndexWriter.install_panic` (`cfg(test)`): `tests`; `PositionState`'s `codes`, `latest`,
    `dirty_values`, `bits`, `expected_bits`: `check.rs`, `tests`; `dirty_since`: `check.rs`
    (`check_rules_at`), `tests`; `IndexWriter::new`, `load`: `maintain.rs` (`IndexBuild::build`);
    `apply_mutation`, `replay_exact`, `settle_loaded`: `tests`; `codes_with_bits`: `check.rs`;
    `ROW_CHECK_VALUES`: `tests`; `LoadedIndexWriter.writer`: `check.rs`; `PruneCursor.in_row`
    → `pub(in crate::index)`: `tests`; `InRow` → `pub(in crate::index)` (rustc's
    `private_interfaces` lint once `in_row` reaches `index`). No `pub(crate)` or `pub` was
    added; `PruneCursor.after` and every other field stay private.
  - **Globs (9), the narrowest that keeps today's paths:** `pub use shared::*` (`IndexStats`
    and `PruneHook` are `pub`; `lib.rs` re-exports `index::IndexStats`); `pub(crate) use` for
    `codes`, `keep`, `read`, `root`, `writer` (widest items `pub(crate)`; outside users:
    `facets.rs`, `persist.rs`, `index_file.rs`, `loaded.rs`, `accessors.rs`, `ddl.rs`,
    `open.rs`, `lib.rs`, `testing.rs`, `index_file_tests.rs`, `checkpoint_capture_tests.rs`);
    `#[cfg(feature = "testing")] pub(crate) use check::*` and `#[cfg(any(doc, feature =
    "testing"))] pub(crate) use maintain::*` (**interpretation:** without the gate the plain
    library warns "unused import": `check.rs` holds only gated items, and `IndexBuild` is used
    outside `maintain.rs` only by `check.rs` and tests; `doc` keeps the parent's
    ``[`IndexBuild`]`` link resolving; `check-disallowed.sh` forbids a `cfg` naming both `test`
    and `feature = "testing"`, so the gates name the feature, which every test build enables
    through the self dev-dependency); `pub(crate) use prune::*` in `writer.rs`.
  - **Intra-split imports (46)**, each "as in the source" except `prune.rs`'s `use
    super::IndexWriter` (`rizzdb_txn::index::writer::IndexWriter`, the type's new home): the
    nine globs; `use super::{…}` per child (`writer/prune.rs`: `crate::index::{IndexRoot,
    Keeps, bump, position_mut}`). **Narrowed `cfg` on imports:** `check.rs` imports under
    `#[cfg(feature = "testing")]` what only its `testing`-gated items use (`BTreeMap`,
    `BTreeSet`, `IndexId`, `Timestamp`, `Value`, `RepId`, `SyncBuild`, `IndexRoot`,
    `IndexBuild`, `PAGE`, `insert_bit`, `position_mut`) and `LoadedIndexWriter` under
    `#[cfg(all(test, not(loom)))]`; `shared.rs` `EngineInner` and `maintain.rs` `PruneHook`
    under `testing`; `IndexWriter` under `#[cfg(doc)]` in `codes.rs`, `root.rs`, `shared.rs`
    (doc links only). The parent keeps, under the `cfg` of the test modules that read them
    through `use super::*`, 27 of its names (and `AtomicUsize` ungated, for `bump`): `#[cfg(test)]` for both modules,
    `#[cfg(all(test, not(loom)))]` or `#[cfg(all(test, loom))]` for one,
    `#[cfg(all(test, not(loom), debug_assertions))]` for `Applied` (used only in a
    `debug_assertions` test), and `SyncWriter` under `any(doc, all(test, loom))`, `Txn` under
    `doc` (the module docs' links). Each from its old path.
  - **Hazards checked.** (1) Match patterns: no arm of the production code or the tests has a
    bare constant as its pattern (searched; `NONE`, `UNKNOWN`, `PAGE`, `VALUE_PAGE`,
    `ROW_CHECK_VALUES` are compared, not matched), and clippy `-D warnings` is clean in every
    configuration. (2) Doc links: with `--document-private-items` the unresolved links in the
    index files are the same before (`a69b918`) and after, 4 without features and 5 with all
    (`IndexWriter::settle` ×3, `IndexWriter::check_rules`, and `exact_root` with features: all
    stale before the split). (3) Traits: every file was generated with all five traits of the
    parent's imports (`HasLower`, `SyncBuild`, `SyncWriter`, `Gc`, `TableReader`) and only the
    ones rustc reported unused were removed, so no call lost a trait that was in scope; no
    inherent method of `IndexWriter`, `IndexBuild` or `IndexRoot` shares a name with a method
    of those traits (compared name by name). `check.rs` needs `SyncBuild` for
    `IndexBuild::build`; the tests need it too, and `loom_tests` needs `SyncWriter` (`apply`,
    `advance`, `publish`, `attach`). (4) `cfg` attributes on items and `impl` blocks moved
    with them (the script checks the effective `cfg`). (5) The test modules' `use super::*`
    still reads `crate::index`, whose globs supply every name they used.
  - **ADRs:** 0031 (`index.rs:463`, `index.rs:927`) and 0032 (`index.rs:2183`) cite the file
    by line; each has a dated note in `29ab08f` (printed as the non-`.rs` diff). Its
    `affected_by` was already stale: the note says so and names `IndexWriter::names_column`.
  - **Line count** (production / support / test, `rizzdb-txn`): `a69b918` 20 791 / 1 206 /
    38 255, `29ab08f` 20 910 / 1 206 / 38 255; total 57 569 → 57 688. The +119 (code lines of
    the production part, 2 147 → 2 266): `use` lines 24 → 101 (+77: the children's blocks, 9
    globs, the parent's test-gated imports, rustfmt's wrapped lists), `#[cfg]` on imports 1 →
    32 (+31), `mod` lines 0 → 9, +2 for the repeated `impl IndexWriter` header and brace in
    `prune.rs`. No other line changed (no signature re-wrapped). Estimate +200.
  - **Checks on `29ab08f`, local only.** fmt; clippy `--all-targets` and `--lib --bins`
    (`-D warnings`); `check-disallowed.sh`; `cargo nextest run --workspace --profile ci
    --no-fail-fast`: 1 279 run, 1 279 passed. Release clippy `--all-targets -D warnings`; both
    documentation builds with `-D warnings`; `cargo test --doc --workspace` (passed); the loom
    command of `AGENTS.md` (43: `rizzdb-lsm` 3, `rizzdb-txn` 40, among them the four
    `index::loom_tests` models and both `loom_read_guard` models); `cargo nextest run
    --no-fail-fast -p rizzdb-txn`: 636 of 636; the same with `RIZZDB_LSM_TINY=1`: 636 of 636;
    `-E 'binary(crash_loop)'`: 10 of 10. `cargo nextest list --workspace`: 1 335 names, identical to `a69b918`'s (`diff`
    empty).
  - **MIR check (`scripts/check-mir.sh`): pending the tool** (not on `main` when the commit
    was pushed: `git log origin/main -- scripts/check-mir.sh` empty).
  - **MIR, `29ab08f` (added after the push; the tool reached `main` in `645c4f9` while the
    commit's checks ran).** My run, `scripts/check-mir.sh 29ab08f --work <scratchpad>` (the
    version of `645c4f9`): **EQUAL (13 771 items in 1 crate × 4 configurations)**, 41 items
    whose path changed (path map), 224 bodies of re-homed `impl` blocks, 227 s; the same verdict
    as the coordinator's run (note above).
  - **Commit 2, `ff2c632`: the two inline test modules become `index/tests.rs` and
    `index/loom_tests.rs`.** Generated by a script from the file at `29ab08f` (each body
    de-indented by four spaces; every body line was blank or indented), then `cargo fmt`. The
    parent's lines become `#[cfg(all(test, not(loom)))] #[allow(clippy::unwrap_used)] mod
    tests;` and `#[cfg(all(test, loom))] #[allow(clippy::unwrap_used)] pub(crate) mod
    loom_tests;`, the attributes, names and visibility of the inline modules. No test file's
    text changed beyond de-indentation and rustfmt (joined lines: 4 in `tests.rs`, 2 in
    `loom_tests.rs`). `scripts/count-lines.sh` lists both files in the same commit
    (`--self-test` ok). **`scripts/check-move.py ff2c632` (the version of `fd2836e`, unchanged
    on `main`): MOVE (.rs only); 1 other file to read (2.7 s)**, no flag, no trailer; tried
    first on a trial `commit-tree` object. Block map (2): `index.rs:96-2527` →
    `index/tests.rs:8-2435` (42 items), `index.rs:2540-3005` → `index/loom_tests.rs:8-471` (17
    items; one through the rustfmt fallback: `loom_two_positions_prune_one_while_a_commit_changes_the_other`,
    2 rustfmt runs, 0.1 s). Impl headers (1): `impl Model` moved. Visibility 0, intra-split
    imports 0. Modules (2): `mod tests` (file) replaces the inline one at `index.rs:88`, `mod
    loom_tests` (file) the inline one at `index.rs:2532`, attributes equal. Non-`.rs` (1):
    `count-lines.sh`. **MIR: `scripts/check-mir.sh` on the trial object of the same tree
    (`ff2c632`, before the push): EQUAL (13 771 items in 1 crate × 4 configurations)**, path
    map 0, 274 s.
  - **Line count, commit 2** (production / support / test): `29ab08f` and its notes `43fdb7d`
    57 688 / 2 827 / 68 771; `ff2c632` 57 694 / 2 827 / 68 757; `rizzdb-txn` 20 910 → 20 916 /
    1 206 / 38 255 → 38 241. **The totals are not unchanged, against the expectation in the
    item's brief**: +6 production are the two three-line `mod` declarations (attribute, attribute,
    `mod x;`), which `count-lines.sh` counts as production because they are outside any test
    module; −14 test are the eight lines the inline modules' headers and closing braces had
    (cfg, allow, `mod x {`, `}`, twice) and the six lines rustfmt joined after de-indentation
    (bodies 2 193 → 2 189 and 404 → 402 code lines). No body line changed class. For the item:
    production +125 (57 569 → 57 694; estimate +200), test −14, support 0.
  - **Test names.** `cargo nextest list --workspace` at `a69b918`, `29ab08f` and `ff2c632`:
    1 335 lines, identical (`diff` empty); `.config/nextest.toml` names no `index::` path; the
    loom filter `loom_` still selects the four `index::loom_tests` models.
  - **Checks on `ff2c632`, local only.** fmt; clippy `--all-targets` and `--lib --bins`;
    `check-disallowed.sh`; `cargo nextest run --workspace --profile ci --no-fail-fast`: 1 279
    run, 1 278 passed; `eshop_paced_analytics_skips_above_its_capacity` (the known
    load-sensitive test; the MIR builds ran at the same time) failed once and passed alone.
    Release clippy `--all-targets -D warnings`; both documentation builds with `-D warnings`;
    `cargo test --doc --workspace` (passed); the loom command of `AGENTS.md` (43: `rizzdb-lsm` 3,
    `rizzdb-txn` 40, the four `index::loom_tests` models and both `loom_read_guard` models
    among them, all passed); `cargo nextest run --no-fail-fast -p rizzdb-txn`: 636 of 636; with
    `RIZZDB_LSM_TINY=1`: 636 of 636; `-E 'binary(crash_loop)'`: 10 of 10;
    `check-bench-plain.sh`: ok (11 commands).
  - **Crash campaign** `scripts/crash-campaign.sh 3300` on `ff2c632` (it holds both commits),
    `summary.txt`:
    ```text
    crash campaign: seeds 3300-3349 x storage {reference lsm column} x async {0 50} %, --rows 300 --iterations 2, backups on, per-run limit 600 s
    binary: rizzdb-experiment, profile release-checked, commit ff2c632877c49f137dc9b7547910202411e79584
    status: complete
    runs: 300, passed: 300, failed: 0, elapsed: 548 s
    ```
  - **For the reviewer:** the item → file placements beyond the table and the readings of it
    (above, commit 1), the 29 visibility keywords, the two `cfg`-gated globs, and the parent's
    test-gated imports.
- **2026-11-27, item 7 (M4: the query AST → `rizzdb-query`, Q1–Q5; the single-crate checks).**
  Commits, in order: `deaed48` (script fix), `03c08b9` (Q1, move), `1ce790d` (Q2, cut), `be79935`
  (Q3, cut), `18936b3` (the schema-test cut), `c402add` (a one-line cut), `68dc1a2` (Q5's
  re-export, cut), `e59ccf2` (Q4 with Q5's import sites, move), then `af87405` (CI and docs:
  the single-crate checks). Pushes: `deaed48` to `68dc1a2` reached `origin/main` inside the
  scripts agent's push of `c78c10a`, not by me, and before Q1's MIR verdict; `e59ccf2` and
  `af87405` reached it the same way before Q4's (decision 102). I pushed nothing. All checks below are local
  checks only.
  - **Site counts against the spec.** Q1: 41 unit-test sites under `crates/*/src` (core 12, log
    10, lsm 7, query 3, txn 9 lines; counted as in the spec, one per line) and 8 in
    `rizzdb-lsm/tests`, as the spec says. Q5: 47 import sites (`rizzdb-bench` 16, `rizzdb-query`
    26, the model 4, `rizzdb-txn/tests/common` 1), as the spec says, plus `rizzdb-core`'s own 2
    (`error.rs`'s field path, rewritten in Q2; `schema.rs`'s test, the cut).
  - **`deaed48`, `check-move.py`: a module that becomes a crate of its own.** The script
    crashed on Q1: the removed `mod seed`'s rewrite target is a crate root, an empty module
    path. It also matched `Move-Allow-Pub:` against `rizzdb_seed as seed` instead of the alias.
    Fixed, with three fixtures (one must pass, two must fail). The verdicts on the earlier
    moves are unchanged.
  - **Q1, `03c08b9`, a move.** `tests/model/src/seed.rs` → `tests/seed/src/lib.rs` (`git mv`,
    unchanged): the new member `rizzdb-seed` (dependencies `proptest`, `rand`). The 49 sites
    are rewritten `rizzdb_model::seed::` → `rizzdb_seed::`. `rizzdb-core` and `rizzdb-lsm` replace
    the `rizzdb-model` dev-dependency by `rizzdb-seed`, which ends core's test cycle with the
    model. `rizzdb-log`, `-txn` and `-query` add `rizzdb-seed`. The model says `pub use
    rizzdb_seed as seed;` in place of `pub mod seed;`. The other integration tests are
    unchanged and keep `rizzdb_model::seed`. `count-lines.sh` counts only `crates/`, so the
    seed crate is not counted, and no list changes.
    `scripts/check-move.py 03c08b9` (the version of `c78c10a`): **MOVE (.rs only); 9 other
    files to read (5.8 s)**. Trailers: `Move-Rewrites: rizzdb_model::seed::=rizzdb_seed::` (49
    in the text, 44 resolved paths) and `Move-Allow-Pub: seed` (the re-export keeps the public
    path that `pub mod seed` had). Block map (1): `tests/model/src/seed.rs:1-97` →
    `tests/seed/src/lib.rs:1-97` (14 items). Visibility (1): `pub use rizzdb_seed as seed`.
    Modules (1): `mod tests` inline, as before. `Cargo.toml` changes 12, all listed by the
    script: the members, the workspace dependency, and the dev-dependencies above.
    **MIR, `scripts/check-mir.sh 03c08b9 --no-mir-inline`:** NOT EQUAL with the version of
    `645c4f9` (64 differences, every one `seed::X` against `rizzdb_seed::X`). With `a935340` it
    is NOT EQUAL with 5: the path map finds no `mod` for `rizzdb_model::seed`, now a crate root;
    and `const rizzdb_seed::SEED_VAR` against an unqualified `const SEED_VAR` in all four
    configurations. Every function body is equal. Both are the "module becomes a crate root"
    shape and are handed to the scripts agent; **verdict pending its fix.**
  - **Q2, `1ce790d`, a cut (re-homing inside core).** The four `From<…> for Value` impls go to
    `value.rs` after `impl Value`. `AccessPath` goes to `error.rs` after `Error`; the field of
    `Error::AccessPathUnavailable` reads `crate::error::AccessPath`, a path rewrite. The new
    `pub mod result` (`result.rs`) holds `ResultSet`, `RowView`, `Rows`, `DEBUG_ROWS`, their
    impls and `result_tests`, unchanged, with a one-line module doc and four imports.
    `query.rs` re-exports `AccessPath` and the three result types until Q4, and loses the two
    imports only those types used. **Why a cut:** `query.rs` holds `macro_rules!` (the
    builders), and `check-move.py` fails hard on any split of such a file. Its run gives NOT A
    MOVE with 6 differences: the macro hard fail; the 4 re-export lines (each names the
    item's new home, where the source scope had the item itself); and `result_tests`' `use
    super::*` (its parent module is now `result`). Block map (4): `query.rs:230-241` →
    `error.rs:297-308` (1 item); `662-898` → `result.rs:9-245` (25); `995-1196` →
    `result.rs:254-455` (14); `99-119` → `value.rs:199-219` (4). Impl headers 10, all
    "moved". **MIR (`check-mir.sh 1ce790d`, release with inlining, one crate): EQUAL (3 729
    items in 1 crate × 4 configurations)**, path map 19 (`AccessPath` → `error`; 5 items and
    13 tests → `result`), 41 bodies of re-homed `impl` blocks, 45 s.
  - **Q3, `be79935`, a cut.** `rizzdb-txn` takes `rizzdb-model` as a
    `[target.'cfg(not(loom))'.dev-dependencies]` entry. The new `check-disallowed.sh` rule:
    the word `rizzdb_model` in code (comments and strings are not code) under `crates/*/src`,
    outside `rizzdb-bench/src`, test code included. Its fixture is `tests/fixtures/model/uses.rs`
    (6 of 6 flagged); 159 files are checked and none fails. The loom command, run after:
    43 tests (`rizzdb-lsm` 3, `rizzdb-txn` 40), all passed, and the build compiles no model.
    `check-scripts.sh` passes (shellcheck run).
  - **The schema-test cut, `18936b3`** (the spec's Q4 cut, listed here). `schema.rs`'s
    `evolve_conform_and_slot` loses its last block, 16 lines: `use crate::query::Query`, the
    `bind` closure, `d5` and three assertions. That block becomes
    `query::tests::names_bind_to_live_slots`, which builds the same definitions: the schema
    test's three-column `items`; add `n` Int64 NOT NULL with default 9 at 4, version 2; rename
    column 1 to `cat` at 5, version 3; drop it at 6, version 4; add `cat` Text nullable with
    default Null at 7, version 5. It makes the same three assertions. It moved with the AST in
    Q4 and is now `rizzdb-query`'s `ast::tests::names_bind_to_live_slots`.
    `evolve_conform_and_slot` keeps everything else, including `d4.evolve(&reuse, …).is_ok()`.
  - **`c402add`, a one-line cut, not in the spec's table.** `explain`'s signature named
    `&rizzdb_core::query::Query` while the crate docs' example names `rizzdb_core::query::{…}`.
    After the move these need `crate::` (or nothing) and `rizzdb_query::`, and one path rewrite
    per file cannot give both. The signature now names `Query` through a `use` line, which Q4
    removes when `pub use ast::*` supplies the name.
  - **`68dc1a2`, Q5's re-export, a cut.** Added text cannot be part of a move commit (the
    "existing destinations" rule). The model re-exports the AST at its root: `Agg`, `AggFunc`,
    `BoundAgg`, `BoundExpr`, `BoundQuery`, `CmpOp`, `Expr`, `Order`, `Query`, `avg`, `col`,
    `count`, `count_star`, `lit`, `max`, `min`, `sum`. It does so from `rizzdb_core::query`
    until Q4 rewrites the path. `rizzdb-txn/tests/common` imports `rizzdb_model::Query`.
    **Interpretation:** "re-exports the AST" is read as the AST items listed in Q4, at the
    model's root (the model's own `query` module is its evaluator); `AccessPath` and the
    result types are not re-exported.
  - **Q4 (with Q5's import sites), `e59ccf2`, a move.** I did not split Q4 and Q5 into
    separate compilable commits: `rizzdb_core::query` cannot remain once the file has moved,
    since core cannot depend on the query crate. So the move commit holds the import-site
    rewrites, under the "existing destinations" rule. `git mv` of
    `crates/rizzdb-core/src/query.rs` → `crates/rizzdb-query/src/ast.rs`; its `crate::` paths
    become `rizzdb_core::` (11). Core drops `pub mod query`. `rizzdb-query`'s `lib.rs` gains
    `mod ast;` and `pub use ast::*;` and loses `c402add`'s `use` line; its doc example reads
    `rizzdb_query::`. The 6 module sites become `crate::`; `rizzdb-query/tests` (18), the bench
    (16) and the model (5, the re-export included) become `rizzdb_query::`. The model gains a
    normal dependency on `rizzdb-query`. README: the crate table (core: query results;
    query: the AST and binder; the model: evaluates and re-exports the AST; a new
    `tests/seed` row) and the architecture sentence. `Cargo.toml` descriptions of
    `rizzdb-core`, `rizzdb-query` and the model. No ADR cites `query.rs` (searched).
    **`scripts/check-move.py e59ccf2` (the version of `c78c10a`, the scripts agent's
    re-export rules): MOVE (.rs only); 5 other files to read (3.8 s)**, no flags. Trailer
    `Move-Rewrites:`, 10 rewrites, each a path prefix scoped to its files:
    `crate::=rizzdb_core::@crates/rizzdb-query/src/ast.rs` (11 in the text, 13 resolved);
    `rizzdb_core::query::=crate::@…/src/exec.rs` (2, 4), `exec_kernel_tests.rs` (1, 0),
    `facets.rs` (1, 0), `kernels.rs` (1, 2), `plan.rs` (1, 0);
    `rizzdb_core::query::=rizzdb_query::@crates/rizzdb-query/src/lib.rs` (2, 12),
    `@crates/rizzdb-query/tests/*` (18, 70), `@crates/rizzdb-bench/**` (16, 16),
    `@tests/model/**` (5, 10). Block map (2): `rizzdb-core/src/query.rs:1-769` →
    `rizzdb-query/src/ast.rs:1-769` (54 items); `rizzdb-query/tests/differential.rs:654-740` in
    place (1 item, through the rustfmt fallback: `forced_table_columns_at_visible_ts_is_covered`,
    whose `use` group rustfmt rewrapped). Impl headers 0. **Visibility (5):** `ast.rs`'s `pub
    use rizzdb_core::error::AccessPath` and `pub use rizzdb_core::result::{ResultSet, RowView,
    Rows}` (as in the source), and `lib.rs`'s `pub use ast::*` (as in the source: `pub mod
    query`'s items were public). These are `rizzdb-query`'s new public API; no
    `Move-Allow-Pub:` was needed. Intra-split imports (1): `use ast::*`, "glob of the moved
    module `rizzdb_core::query`". Modules (2): `mod tests` inline as before; new `mod ast`
    (private). `Cargo.toml` changes (1): the model's dependency on `rizzdb-query`. Non-`.rs`
    (5): `Cargo.lock`, README, three `Cargo.toml`. Before `c78c10a` the script reported 295
    differences (rebinding through the root re-export, rewrite targets, the two globs). I
    proposed rules for these; the scripts agent implemented them in `c78c10a`, and my own
    draft was not committed.
    **MIR, `scripts/check-mir.sh e59ccf2 --no-mir-inline` (the version of `a935340`, 863 s):
    NOT EQUAL, 52 differences, all of four tool kinds:** (1) the macro-made builders `sum`,
    `max`, `min`, `avg`, `count` print as `rizzdb_query::ast::X` before and as rustc's visible
    path `rizzdb_query::X` after; (2) in `Query::bind`, the closure type of
    `TableDef::live_columns` prints as `{closure}` within core and with its def path from
    another crate; (3) rizzdb-bench's `experiments` test holds `CARGO_BIN_EXE_rizzdb-memory`,
    whose before/after target paths differ in length; (4) the path map finds no `mod` for
    `rizzdb_core::query` (renamed `ast` in another crate). Path map: 17 items and 5 tests
    `rizzdb_core::query` → `rizzdb_query::ast`. **Verdict pending the scripts agent's fix.**
  - **After the item:** `grep -rn "rizzdb_core::query\|core::query" crates tests` is empty, and
    `rizzdb_core` has no `query` module.
  - **The single-crate checks** (the spec's "Consequences"): `cargo check -p <crate>
    --all-targets` for `rizzdb-log`, `rizzdb-lsm`, `rizzdb-txn`, `rizzdb-model`, each alone, in
    `AGENTS.md`'s full tier, `docs/development-process.md`'s full tier and `ci.yml`'s `full`
    job. On `e59ccf2` all four pass with 0 warnings (11, 7, 11 and 6 s warm).
  - **The fast profile** (`cargo nextest run --workspace --profile ci --no-fail-fast`, warm
    builds, 4 cores): before (`22bff7d`) 1 279 run in 223.5 s; after (`e59ccf2`'s code) 1 280
    run in 210.1 s. Both runs failed only `eshop_paced_analytics_skips_above_its_capacity`,
    the known load-sensitive test, which passed when run alone. The cold build time was not
    measured.
  - **Test names** (`cargo nextest list --workspace`): 1 335 before, 1 336 after. Moved
    (renamed paths): `rizzdb-core query::result_tests::{debug_prints_logical_rows,
    equality_is_logical, new_checks_column_types, new_checks_the_column_count,
    new_drops_empty_batches, row_views_cross_boundaries}` → `rizzdb-core result::result_tests::…`
    (Q2); `rizzdb-core query::tests::{binding_checks_names_and_types,
    column_comparisons_are_normalized}` → `rizzdb-query ast::tests::…` (Q4);
    `rizzdb-model seed::tests::{fixed_seeds_ignore_the_master_of_a_run,
    splitmix_is_deterministic_and_mixes}` → `rizzdb-seed tests::…` (Q1). New:
    `rizzdb-query ast::tests::names_bind_to_live_slots` (the cut;
    `schema::tests::evolve_conform_and_slot` stays). None was deleted.
    `.config/nextest.toml` names no moved test.
  - **Line count** (`count-lines.sh`, production / support / test): before 57 694 / 2 827 /
    68 757. Q1 57 694 / 2 827 / 68 756 (−1 test: rustfmt joined a line of `kernels.rs` after
    the shorter path). Q2 57 699 (+5: `pub mod result`, `result.rs`'s four imports, two
    re-export lines, minus two imports). Q3 unchanged. The schema cut 68 795 (+39 test). In
    `c402add`, 57 700 (+1 `use`). Q4 57 700 / 2 827 / 68 793 (−2 test: the rustfmt rewrap in
    `differential.rs`). **For the item: production +6 (estimate +50), test +36 (estimate
    +30), support 0.** Per crate after: `rizzdb-core` 2 884 / 0 / 2 766, `rizzdb-query` 3 079 /
    0 / 4 837.
  - **Checks on `e59ccf2`'s code, local only.** fmt; clippy `--all-targets` and `--lib --bins`
    (`-D warnings`); `check-disallowed.sh`; `cargo nextest run --workspace --no-fail-fast`
    (default profile): 1 336 of 1 336 passed. `cargo test --doc --workspace` passed (the
    crate example of `rizzdb-query` now reads `rizzdb_query::`). Release clippy `--all-targets
    -D warnings` is clean. Both documentation builds with `-D warnings` pass. The loom
    command: 43 passed (3 + 40), and no `rizzdb-model` or `rizzdb-query` is compiled.
    `check-bench-plain.sh` ok (11 commands); the four single-crate checks pass. On
    `68dc1a2`, in a worktree, all per-push checks pass (nextest `ci` 1 280 of 1 280).
    `check-scripts.sh` passes on `deaed48` and `be79935`. **Not run:** `RIZZDB_LSM_TINY=1` and
    `RIZZDB_STORAGE=column` full runs, and the crash campaign (batch gate).

- **2026-11-27, note on cut C4 (code review of batch 2, finding 14; the approved spec text is
  not rewritten).** The spec's C4 row names three types made `pub` (`LsmColumnScan`,
  `MergeAllScan`, `ColumnScanStats`). `27800a4` made six items `pub`: those three and the three
  their public signatures name, `ColumnScanInput`, `ScanChunk` (structs) and `ColumnChunks` (a
  trait), as its commit message says. `ColumnScanInput`'s fields became private again in
  finding 11's fix (`ColumnScanInput::new`).

- **2026-11-27, item 8 (`ce96619`): probe lint → visibility; `Table.storage` private.**
  `Table.probe` and `Table.storage` are private fields in `table.rs`. **Delegate form
  (interpretation):** the spec asks for named delegates on `Table` and for nothing else of
  `LsmAuthority` to be reachable through a `Table`. The storage callers hold the authority past
  the catalog snapshot (`storage_of`, `storage_tables` return an owned `Arc` and the storage
  task, the stall rules and the build call it later), and the `lsm` probe use hands its closure
  `&LsmAuthority`. Delegates returning `&LsmAuthority` would keep everything reachable, and
  delegates directly on `Table` would make callers hold an `Arc<Table>` instead of the
  authority's `Arc` (a lifetime change). So `Table::storage()` returns `Option<&LsmStorage>`
  and `Table::lsm()` returns `Option<LsmHooks<'_>>`: two handles in `table.rs` with private
  fields (`LsmStorage(Arc<LsmAuthority>)`, `Clone`; `LsmHooks<'a>(&'a LsmAuthority)`, `Copy`)
  whose methods forward to the authority's method of the same name, same arguments, nothing
  else. Cloning an `LsmStorage` is the `Arc` clone `t.storage.clone()` was.
  - **Uses found** (`grep -rn "\.storage\b\|\.probe\b" crates/rizzdb-txn`, then each
    `storage_of`/`storage_tables` result followed; `def.storage`, `lsm::tests`' `storage`
    flag and `synchronous.rs`' `probe` are other fields). Probe, six: `stats.rs`
    `key_index_len` → `Table::key_count`; `sink_calls` → `Table::sink_calls` (`testing`);
    `version_count` → `Table::version_count`; `txn.rs` P0 cross-checks →
    `Table::changed_after`, `Table::key_changed_after`; `lsm_control.rs` `with_lsm_probe` →
    `Table::lsm` (its closure takes `LsmHooks`). The literal in `testing.rs`'s `with_faults`
    → `Table::with_wrapped(wrap)` in `table.rs` (`wrap` takes the four production `Arc`s in
    the order the literal moved them and returns the wrapper; `with_faults` stays in
    `testing.rs`, so `FaultyTable` stays private there). Storage field, eight: `storage.rs`
    `storage_tables`, `storage_of`, `has_storage_tables`, `admit_storage` (its `let lsm =
    &**lsm;` line goes: `table.storage()` is already the reference the rules take);
    `open.rs`'s and `ddl.rs`'s `start_storage`; `recovery.rs`'s `spill` and its spill check
    → `Table::storage()`. The four `&LsmAuthority` parameters of `storage.rs`
    (`storage_step`, `storage_step_inner`, `freeze_step`, `stall_of`) take `&LsmStorage`.
  - **`LsmStorage`'s 26 delegates** (callers): `table`, `config`, `trees`, `level0_runs`,
    `storage_view`, `storage_started`, `task_dead`, `flush_step`, `memtable_merge`,
    `install_memtable_merge`, `compact_step`, `corruption`, `flush_retry_at`,
    `compaction_retry_at`, `flush_oldest` (`storage.rs`: the task, the stall rules and the
    help steps); `freeze_at`, `mark_explicit_idle` (`checkpoint_capture.rs`; `freeze_at` also
    `storage.rs` and `lsm_freeze`); `mark_task_dead` (`maintenance.rs`); `start_storage`
    (`open.rs`, `ddl.rs`); `spill` (`recovery.rs`); `retire_files`, `index_upper_bytes`,
    `backfill_write`, `backfill_merge`, `install_backfill` (`build.rs`); `compact_all`
    (`lsm_compact_all`). **`LsmHooks`' ten:** `flush_oldest`, `trees`, `compact`,
    `compact_level0`, `group_histogram`, `row_runs`, `status`, `run_ids`, and under `testing`
    `set_install_hook`, `set_flush_hook` (the `lsm_*` wrappers). Outside its own module,
    `LsmAuthority` is now named only in `table.rs` and `open.rs`.
  - **Lint, fixture, markers, docs:** the awk probe rule of `check-disallowed.sh`,
    `tests/fixtures/probe/calls.rs` and the seven `// probe:` markers are deleted; the comments
    of `test_items` (now shared by the dispatch and raw-parts rules) no longer refer to it.
    ADR 0024 gets the dated amendment "Phase 29b" and its header line; the ADR index row
    follows. The README, the process document, `AGENTS.md` and the other ADRs do not mention
    the lint or the marker (searched), so no other prose changed. Criterion 5:
    `grep -n probe scripts/check-disallowed.sh` is empty.
  - **Test names** (`cargo nextest list --workspace`): 1 336 before and after, identical.
  - **Line count** (`count-lines.sh`): before 57 700 / 2 827 / 68 793, after 57 906 / 2 819 /
    68 793: **production +206 (estimate +80), support −8 (`testing.rs`), test 0 (estimate
    −60).** The production lines are the two handles' 36 forwarding methods and the six
    probe delegates; the estimate counted six delegates and the fixture, which
    `count-lines.sh` does not count (it counts `crates/` only).
  - **Checks on `ce96619`'s tree, local only:** the per-push set passed (fmt, both clippy
    runs, `check-disallowed.sh`, nextest `ci` 1 280 of 1 280).
- **2026-11-27, the batch-2 review findings handed to item 8's batch (11–15, 17).**
  - **11 (`0babbbb`).** `ColumnScanInput`'s fields are private; its one constructor
    `ColumnScanInput::new(root, sources)` takes the root it will hold and a closure that reads
    the memtables and the version from it, which `LsmRoot::column_scan_input` passes (the same
    clones in the same order, then the box). `corrupt` and `zone_of` were `pub(super)` in a
    crate-root module (all of `rizzdb_lsm`) and are private; the child `merge_all` still sees
    them. Considered and left: the `pub` fields of `ColumnScanStats` and `ScanChunk`,
    `ColumnChunks`, `LsmColumnScan::new`/`merge_all` (all named by `rizzdb-txn`), and
    `MergeAllScan::new` (only `colscan.rs` calls it, but the public `merge_all`'s doc links to
    it, and a private target would fail the documentation build). Line count: `rizzdb-lsm`
    +9 production, `rizzdb-txn` −2.
  - **12 (`6934bff`).** `scan`'s oracle branch in `colscan_tests.rs` no longer goes through
    the engine's merge-all switch: `merge_all_oracle` opens `LsmColumnScan::merge_all` on an
    input built in the test from `LsmAuthority::load()`: the active memtable's rows, the
    frozen ones sorted newest first by `freeze_ts` (not in the root's stored order), the
    version. `assert_scans_equal` compares the scan with the oracle first, then the oracle
    with the reference (the dropped `rows == want` follows from the two). Both differentials
    using the oracle go through it: `scan_equals_merge_all` and
    `typed_filter_never_passes_a_null`. The engine's switch stays covered by
    `tests/column_scan.rs` and `tests/column_tables.rs`. **Mutations** (each restored from a
    saved copy, diff empty after): (1) `column_scan_input` skips the newest frozen memtable
    (`.skip(1)`): `scan_equals_merge_all` fails at "the scan against merge_all, [ColumnId(0),
    ColumnId(1)] None max 1 at 2". (2) The frozen memtables oldest first (`.rev()`): passes;
    the scan decides a sequence by the newest entry at or below the snapshot across holders,
    so the memtable order is not visible in its rows (an equivalent mutant as far as the
    result goes). Test lines +33.
  - **13 (`2a153ad`).** `lsm/read.rs`'s module doc says what it holds: the readers read the
    published root, a column scan takes the `schema` lock once when it opens, `schema()`
    takes the `schema` mutex and `storage_view` the `durability` mutex. Documentation only.
  - **14 (`4350e73`).** `AGENTS.md`: a move between crates is checked with
    `scripts/check-mir.sh REV --no-mir-inline` (row 100). The spec's item 5 row records C5's
    MIR verdict. C4's six `pub` items: the dated note above.
  - **15 (`24e3bf9`).** `count-lines.sh`: (a) an attribute after `#[cfg(test)]` stays open
    while its `[` outnumber its `]`, in the classification and in the module self-check; (b)
    a file under the module directory of a listed test file (`x_tests/…` for `x_tests.rs`,
    `d/…` for `d/mod.rs`) that is not listed is an **error** naming it: the header classifies
    test files by the fixed list and makes an unlisted test-like file an error, and a child
    module of a test module is reachable only through it, so the error follows that intent
    (counting it with its parent's class would let the list go stale silently); (c) an `awk`
    failure prints "awk failed (status N) counting FILE". Self-test: eight new checks (a
    test module after a multi-line attribute; a multi-line attribute before a non-module item,
    still production; an indented test module after one, an error; an unlisted child and
    grandchild of a test file, errors; the same listed, test; a silent `awk` failure). The
    HEAD script with these checks added fails exactly the five that expect the new behaviour.
    **Totals on the tree before and after the fix: 57 913 / 2 819 / 68 826, unchanged; no
    line changed class.**
  - **17 (`9a2d29c`).** The slot lint also scans `crates/rizzdb-lsm/src/colscan.rs` and
    `colscan/` (79 files, was 77), and a scope check fails, naming the file, if either moved
    file is not scanned. The fixture is unchanged (interpretation): the rule's awk program is
    path-independent and its fixture already proves it fires, so what was missing was scope;
    the scope check is that guard. Shown: a temporary `.values()[0]` line in each of the two
    files was reported; with `merge_all.rs` moved away the scope check failed; both restored.
  - **Line count at the end** (`4350e73`): 57 913 / 2 819 / 68 826 (from 57 700 / 2 827 /
    68 793 before item 8: production +213, support −8, test +33).
  - **Checks, local only.** Per code commit: `ce96619`, `0babbbb`, `6934bff` the per-push set
    (fmt, both clippy runs, `check-disallowed.sh`, nextest `ci`; on `0babbbb` and `6934bff`
    only `eshop_paced_analytics_skips_above_its_capacity` failed, passing alone); `2a153ad`
    (documentation comment) fmt only; `9a2d29c`, `24e3bf9` `check-disallowed.sh` and
    `check-scripts.sh` with shellcheck (installed here). **On `4350e73`** (the other agent's
    uncommitted `scripts/check_mir.py` in the working tree, no Rust): fmt; clippy
    `--all-targets` and `--lib --bins`; `check-disallowed.sh`; nextest `ci` 1 280 of 1 280;
    nextest full 1 335 of 1 336 (`eshop_paced_analytics_skips_above_its_capacity` failed,
    passed alone with the other two load-sensitive tests); `RIZZDB_LSM_TINY=1` and
    `RIZZDB_STORAGE=column` full 1 336 of 1 336 each; doctests; release clippy; loom 43 (3 +
    40); both `cargo doc` builds with `-D warnings`; `check-bench-plain.sh`; the four
    single-crate checks with 0 warnings; `check-scripts.sh`. Not run: the crash campaign, the
    MIR check (no move commit in this batch).

- **2026-11-27, the fixes for the code review of item 8** (the last table of the review log).
  - **Row 1 (`a7b3e5b`).** `count-lines.sh`: an attribute line is read as a logical line,
    joined with the lines that follow until its `[` and `]` balance, counted with string
    literals (escapes honoured) and `//` comments stripped; the test-`cfg` check (counted
    module and self-check) runs on the joined line, so a multi-line `cfg(all(test, …))` counts.
    A file under a `tests/` directory below `src` that is not listed is an error naming it.
    Six new self-test cases (`[` in an attribute string; `]` in a string of a multi-line
    attribute; a multi-line `cfg` before a test module; an indented test module after one, an
    error; `x/tests/mod.rs` and `tests/helper.rs` unlisted, errors); the HEAD classifier with
    them added fails all six. **Totals 57 913 / 2 819 / 68 826, unchanged, and every file's
    two counts equal the old script's.** Header comment updated.
  - **Row 5, finding 4 (`6ef9451`).** The slot rule scans all of `crates/rizzdb-lsm/src` with
    the test-file exemption of rizzdb-txn and rizzdb-query (107 files, was 79; no hit). The
    hand-pinned scope check is replaced by a check that each of the three directories exists.
    Shown: a planted `.values()[0]` in `colscan.rs` and in `compact.rs` were both reported (the
    old scope reported only the first); plants removed.
  - **Row 5, findings 2 and 9 (`1695172`).** The docs of `ColumnScanInput` and
    `ColumnScanInput::new` say what is enforced (private fields: no struct literal outside
    `colscan`; `new` holds the root it hands to the closure) and what is not (that the closure
    reads only that root). `MergeAllScan::new` is `pub(super)`; `LsmColumnScan::merge_all`'s
    `# Errors` no longer links to it.
  - **Row 5, finding 6: not done (stopped, as the brief required).** Both scans break a tie
    of equal timestamps by source index: `LsmColumnScan::merge` with `consume`'s strict
    `t > b` and `MergeAllScan::next_sequence` with `t > *bt`, so the first source in index
    order (memtables first, active then frozen) wins when two sources hold the same sequence
    at the same timestamp. The order is therefore not shown to be insignificant by the code
    alone; it is only if no two sources can hold one `(sequence, ts)` with different contents.
    The "newest first" docs of `ColumnScanInput` and `LsmRoot::column_scan_input` are
    unchanged; the decision goes back to the coordinator.
  - **Row 8 (`58ea375`).** ADR 0024's Phase 29b amendment: no per-use justification is
    demanded any more (review, not a lint, guards new uses of the `Table` delegates and
    `Table::lsm()`); `TableProbe::lsm`'s signature also names `LsmAuthority`, which is why it
    is `#[doc(hidden)] pub`.
  - **Checks on `58ea375`, local only:** fmt; clippy `--all-targets` and `--lib --bins`;
    `check-disallowed.sh`; `check-scripts.sh` (shellcheck run); nextest `ci` 1 279 of 1 280
    (`eshop_paced_analytics_skips_above_its_capacity` failed, passed alone); both `cargo doc`
    builds with `-D warnings`; `check-bench-plain.sh`; `count-lines.sh`. Not run: the full
    checks.

- **2026-11-27, the third code review's findings (batch 3; delegated agent, local checks).**
  Commits: `d8a6f9d` (findings 1, 2; the inlined-release mode), `0fbe418` (4, 5), `90459db` (6),
  `1137cef` (7), `1d11f97` (9), `14418b5` (10), `10a70a1` (3). Findings 8 and 11 were accepted
  or recorded by the review.
  - **Finding 1 (and 2): both tools resolve a name for every configuration.**
    - **Interpretation.** The brief's literal rule (a `use` under any `cfg`, or any module-level
      macro invocation, makes every other name looked up there unresolved) made seven real
      commits unprovable. Measured with that rule: `29ab08f` 383 differences, `83f3d95` 352,
      `1ce790d` 74 (6 before), `ee4f204` 12, `e59ccf2` 3, `f09c316` 3 (1 before), `7d351ec` 1.
      All of them came from names bound under a `cfg` in `sync` and test modules (`LsmConfig` in
      `rizzdb_txn::lsm::env`), `29ab08f`'s gated `use check::*`, and every module with a
      `thread_local!`.
    - **The rule taken instead (`ModuleDB.resolve_def`).** A name bound unconditionally and
      explicitly is that binding. Otherwise the name has every binding it may have in some
      configuration:
      - a definition or explicit `use` under a `cfg`;
      - an item a module-level macro invocation makes, read from a `macro_rules!` of the same
        file (the input's identifiers and the item names its body writes), `thread_local!` (its
        statics) or `proptest!` (its functions);
      - unless such an invocation makes it unconditionally, what the globs supply, gated ones
        included.
    - **Where it stays unresolved.** Any other module-level invocation (`include!`, a foreign or
      path-qualified macro) leaves the name unresolved there.
    - **How each tool compares.** check-move compares the old and new sets after the commit's
      moves; an unresolved place passes only where it is the same place on both sides. check-mir
      follows a re-export only to a single definition, and lists the paths it compared as
      printed.
    - **Moved invocations.** The items a moved invocation makes move with it (`83f3d95`'s
      `thread_local!`).
    - **Both narrow macro rules are gone,** check-move's glob rule and check-mir's
      `_macro_made`; `agg_builders!` is now read as a definition.
    - **Fixtures.** check-move: `q4t_dead_cfg_import_beside_macro` (variant A),
      `q4t_loom_import_beside_loom_macro` (variant B), `q4t_glob_shadowed_by_macro` (finding 2),
      `q4t_glob_beside_loom_macro` and `q4t_glob_beside_unknown_macro` must fail;
      `q4t_honest_reexport` must pass. check-mir's self-test builds A, B and the control from
      the same trees.
  - **Inlined release, a mode (chosen over a two-command procedure).**
    `scripts/check-mir.sh REV --no-mir-inline --inlined-release-report` builds release again with
    MIR inlining after the verdict and prints each difference as "to be explained"; the exit
    status is unchanged. `AGENTS.md` names it for moves between crates.
    - Q1 (`03c08b9`): 0 differences.
    - Q4 (`e59ccf2`): 4 differences, all in `release`, none in a moved item's own logic:
      - `rizzdb_query::ast::Query::bind`: the inlined `TableDef::live_columns` closure's capture
        prints `{closure} { self: copy _2 }` before (a closure of the same crate) and `{closure}
        { 0: copy _2 }` after (a closure of another crate);
      - `rizzdb_query::exec::run_counted`, `rizzdb_query::exec::run_stream` and `<Plan as
        Display>::fmt`: other inlined scopes, with locals and scopes renumbered (`scope 69
        (inlined <Option<ResultBatch> as IntoIterator>::into_iter)` before against `scope 62`
        after; `Arguments::new::<36, 2>` scopes in `fmt`). Every changed line in the printed
        diffs is a `scope`, a `let`, a `debug` line or a renumbered local; no call, constant or
        operator differs. The diffs are cut at 30 lines each.
  - **Finding 4 (a–e), must-fail fixtures.**
    - a: `gap_impl_body_path_with_header_head`. A body path whose head also starts a path in the
      header is compared on its own.
    - b: `gap_block_use_group_rewritten` (must pass: `gap_block_use_group_moved_only`). A brace
      group after a rewritten prefix is checked item by item.
    - c: `gap_lifetime_mut_type`. `&'a mut T` is a type.
    - d: `gap_impl_super_guard_other_type`. A header path from `self`, `super` or `crate` must
      name the same type.
    - e: `gap_macro_rules_matcher_comma`. A `macro_rules!` keeps its commas.
    - f needs nothing. g, an edition crossed by editing two files in place, is documented in the
      header's limits.
  - **Finding 5.** The rewrites are checked after the items are matched; must-pass fixture
    `rewrite_plus_item_move_in_other_crate`.
  - **Finding 6.** A format template is read piece by piece, masking only the length bytes;
    fixture `template_text_beside_a_location_changed` (NOT EQUAL), twin
    `utf8_text_beside_a_location_moved`.
  - **Every new fixture against the tool before the batch.** check-move: each must-fail case
    gave MOVE, and each new must-pass case failed except the controls (which pass on both).
    check-mir: variant B and the template case were EQUAL. Variant A was already NOT EQUAL in
    the self-test, which builds release with inlining: before the fix it was EQUAL with
    `--no-mir-inline`, the mode used for moves between crates. Self-tests: check-move 133 cases,
    check-mir 44.
  - **Small items.**
    - 7: `check-disallowed.sh` passes (removed identifiers 264 files, raw parts 161); a planted
      `ProjectionDef` and a planted `raw_parts_mut` under `tests/seed/src` are each reported.
    - 9: the loop runs under `bash -e` in CI, and `development-process.md` has none, so only
      `AGENTS.md` changed.
    - 10: a doc cut.
    - 3: the spec row names the verdicts.
  - **Verdicts with the final tools (`90459db`).**

    | Commit | `check-move.py` | `check-mir.sh` |
    | --- | --- | --- |
    | `e59ccf2` (Q4) | MOVE (.rs only, 5) | EQUAL `--no-mir-inline` (13 191 items, 12 crates × 4); inlined release 4 |
    | `03c08b9` (Q1) | MOVE (.rs only, 9) | EQUAL `--no-mir-inline` (35 961, 10 × 4); inlined release 0 |
    | `29ab08f` | MOVE (.rs only, 2) | EQUAL (13 771, 1 × 4) |
    | `ff2c632` | MOVE (.rs only, 1) | EQUAL (13 771, 1 × 4) |
    | `ee4f204` | MOVE (.rs only, 2) | EQUAL (14 533, 1 × 4) |
    | `252808e` | MOVE (.rs only, 4) | EQUAL `--no-mir-inline` (20 843, 2 × 4) |
    | `0bab2ae` (cut) | NOT A MOVE, 7 (unchanged) | EQUAL (20 809, 2 × 4) |
    | `1ce790d` (cut) | NOT A MOVE, 6 (unchanged) | EQUAL (3 729, 1 × 4) |
    | `f09c316` | NOT A MOVE, the one `new pub mod memtable` | EQUAL (21 052, 4 × 4) |
    | `83f3d95` | MOVE (.rs only, 1) | EQUAL (6 276, 1 × 4) |
    | `7d351ec` | MOVE (.rs only, 1) | EQUAL (7 027, 1 × 4) |

  - **Adversarial sets (check-move).** Every reject-expected case is rejected, except:
    - `rev13`: `16` (a `[features]` change listed for reading, by design);
    - `r45/att`: `n4b` (a method call through a trait, a documented limit that check-mir covers)
      and `n8` (a broad `Move-Allow-Pub`, batch 2 finding 11, for item 8);
    - `rev67/atk`: `f3` (a compile error) and `f8` (the documented edition limit).
  - **Adversarial sets (check-mir).** On `rev67/atk`, every attack and every finding case is NOT
    EQUAL, with inlining and without, except `f8` (EQUAL; the item's MIR is the same).
  - **Checks on the final HEAD.** fmt; both clippy commands; `check-disallowed.sh`; `cargo doc
    --workspace --no-deps` with `-D warnings`; `check-scripts.sh` (shellcheck run); both
    self-tests. Not run: nextest, loom, the full tier.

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
| spec | round 1, 6 (major) | `rizzdb-txn`'s integration tests name `Query` and cannot depend on the query crate | Fixed: the model re-exports the AST |
| spec | round 1, 7 (major) | After the model depends on the query crate, single-crate test builds mix feature settings no check builds | Fixed: four `cargo check -p <crate> --all-targets` in the full tier |
| spec | round 1, 8 (major) | `count-lines.sh` would count the split-out test files as production; `memtable/delta.rs`'s class | Fixed: test files added in the commit that creates them; the oracle file stays in the production class |
| spec | round 1, 9 (major) | Review levels below the process for format, compaction and visibility code | Fixed: batches 1–3 at `ultra`; item 8 at `high` |
| spec | round 1, 10 (major) | `rows: Levels` clones a map per scan; `hold` field order; the `Any + Sync` bound | Fixed: `version: Arc<Version>`, `hold: Box<dyn Send>` as the first field |
| spec | round 1, 11 (major) | A generic adapter cannot call an inherent method on two types | Fixed: a small trait `ColumnChunks` in the scan's module |
| spec | round 1, 12 (major) | Split estimates low by 3–5 × (import blocks count as production) | Fixed: re-estimated (+800 for the phase); the line-count criterion is judged at Phase 29's end |
| spec | round 1, 13–15 (minor) | The `schema.rs` test tail cannot move alone; `rizzdb-lsm`'s integration tests use the seed; the scope of `cfg(not(loom))` | Fixed: a rewritten test, named as a cut; 41 + 8 sites; only `rizzdb-txn` needs the gate, and 29c's crates never dev-depend on the model |
| spec | round 1, 16–19 (minor) | Counts in M1; the oracle in ADR 0035's amendment; `scan_stats.rs`'s doc links and visibility; C4's destination file | Fixed |
| spec | round 1, 20–22 (minor) | A one-off scratch check; ADRs citing split files; proptest regression files | Fixed: dropped; a note rule in the header; in the move discipline |

Spec review, round 2 (a second fresh agent, 2026-11-26): "approvable with listed fixes"; no
blocking design gap; 6 major, 6 minor. All applied; no third round. Verified with no finding:
the six probe delegates, that unit tests use only the model's seed, `rizzdb-bench`'s
dependency on the model, the review levels and the ADR amendments.

| Item | Source | Finding (symbol or file) | Resolution |
| --- | --- | --- | --- |
| spec | round 2, 1 (major) | Private `use child::*` globs break paths from outside the split module, and the import rule rejected the globs and every sibling import | Fixed: `pub use child::*` (a glob never widens an item); intra-split paths are allowed and printed |
| spec | round 2, 2 (major) | De-indentation and longer paths let rustfmt flatten block-bodied arms and closures, which the comma rule does not absorb | Fixed: on a token difference the script formats the de-indented, rewritten source with the pinned rustfmt and compares that; a fixture |
| spec | round 2, 3 (major) | 29a's self dev-dependency makes cargo build the plain `rizzdb-txn` under loom, where `loom` is only a dev-dependency; M1's gated oracle is reachable under loom only through that path | Fixed: stated as a precondition here and as a contract clarification in the 29a spec (`loom` as a `cfg(loom)` normal dependency); the loom command runs after M1's third commit and after Q3 |
| spec | round 2, 4 (major) | The split rule named only fields; methods and private items cross the cuts too; one grandchild file needs more than `pub(super)` | Fixed: "fields, methods and private items"; the ceiling is "not visible outside the split's root module" |
| spec | round 2, 5 (major) | The move check must be specified as a lexer and a brace-matched splitter; methods keyed by their source `impl` header; imports by name and scope; existing destinations; the size | Fixed: specified; 650 lines of Python and 300 of fixtures |
| spec | round 2, 6 (major) | `crate::` → `super::` is wrong inside nested modules of the folded crate; `mod delta` must be gated with its oracle | Fixed: `crate::memtable::`; gated together |
| spec | round 2, 7–8 (minor) | Scoped rewrites for Q4/Q5; a temporary re-export after Q2; the `schema.rs` assertions are mid-test; `LsmRoot`'s builder cannot take the loom `Arc` as a receiver | Fixed |
| spec | round 2, 9 (minor) | `index/check.rs` holds inherent `impl` blocks of moving types; 29a's spec said `as_any_mut` is 29b's | Fixed: named as a moving file (29c lists it); the 29a spec says 29c |
| spec | round 2, 10–12 (minor) | `check-scripts.sh` lints only the gateway; the single-crate checks (`rizzdb-lsm` instead of `rizzdb-query`); ADRs and the README following moved files | Fixed |

- **2026-11-26, contract change (coordinator).** Item 8 also makes `Table.storage` private
  behind named delegates. Source: the code review of 29a's item 6 (finding 3): with
  `TableStorage` retired, the field exposes `LsmAuthority`'s hooks and inspection methods
  without the probe marker, and the unwrapped production traits. No call site uses that
  today; visibility is where this phase closes such gaps.

- **2026-11-26, coordinator's answers on item 3.** (a) A private `use child::*` where the
  child has no `pub` item (`manifest/wire.rs`): accepted, and the spec's split rule now says
  so. (b) Imports that became `cfg`-gated (`cfg(doc)` for names used only by doc links,
  `cfg(debug_assertions)` and `cfg(test)` for names used only there): accepted as the
  script's rule allows (each gate narrows; without them the no-warning builds fail); the
  batch's review checks each. (c) `scripts/count-lines.sh` gets the robustness fixes from its
  review at the 29a close before the next split adds files (item 4's first commit).

- **2026-11-26, coordinator's answers on item 4.** Accepted: (1) the glob of a child is the
  narrowest that keeps today's paths working (`pub use` where the child has `pub` items,
  `pub(crate) use` where its widest items are `pub(crate)`, a private `use` otherwise, none
  for a child that holds only `impl` blocks): the spec's rule is "nothing widens and existing
  paths resolve", which this satisfies; (2) the parent keeps `type Handle` and `std_lock`
  (shared by most children, owning no state); (3) the placements beyond the table
  (constructors and `install_flush` in `durable.rs`, the storage-task flags in `flush.rs`,
  `impl Gc` in `retained.rs`, `impl Debug` in `probe.rs`). The batch's review checks them.

`ultra` review of items 1–3 (fresh agent, 2026-11-26; the `/code-review` skill at `max`, which
again made one pass, plus the reviewer's own work). **Verdict: the three moves and the
visibility commit change nothing but location; the script is not yet evidence enough.**

What the reviewer proved independently of the script, with a lexer and item splitter of its
own: the fold (191 items, 16 591 tokens, whole files token-identical), `run.rs` (196 items;
41 byte-layout functions and 10 constants identical; 443 literals equal) and `manifest.rs`
(108 items; 30 byte-layout functions and 18 constants identical; 230 literals equal); the
only token differences are two trailing commas from rustfmt. **And by the compiler:** the MIR
of `rizzdb-lsm` across the `run.rs` split and of `rizzdb-log` across the `manifest.rs` split is
identical in the dev, test, release and `testing` builds; every block of the old
`rizzdb-column` is present in `rizzdb-lsm`. Each of the 60 `pub(super)` of the two splits is
needed (reverted one at a time). All builds, both clippy runs, both documentation builds and
43 loom tests pass at each commit.

| Item | Source | Finding (symbol or file) | Resolution |
| --- | --- | --- | --- |
| 1 | review, `ultra`, 1 (blocking) | `check-move.py` prints MOVE when a name rebinds: an explicit import removed while a glob supplies the name; an item moved into a file whose unchanged import or private function of the same name differs (each reproduced with a probe that prints a different value) | Fixed in `fd2836e`: names resolved in the old and new scope (5 fixtures); MIR equality is the second check, `check-mir.sh` `645c4f9` |
| 1 | review, `ultra`, 2 (major) | Code leaves the build with a MOVE verdict: a destination file that no `mod` line declares; a destination behind an unchanged `cfg`; a module line moved over an item; a dropped `mod` line when its file changes | Fixed in `fd2836e` (reachability, effective `cfg`, `mod` line moves and drops; 6 fixtures); `check-mir.sh` `645c4f9` catches each (self-test) |
| 1 | review, `ultra`, 3 (major) | A `use` whose visibility changes in place is neither printed nor checked (2 of the fold's 53 changes were not printed) | Fixed in `fd2836e`: printed and checked as a re-export (fixture; 4 lines now printed for `0c2c729`) |
| 1 | review, `ultra`, 4 (major) | Two same-named items swap files and callers silently call the other | Fixed in `fd2836e`: the old path must not name another item (2 fixtures); `check-mir.sh` `645c4f9` catches it |
| 1 | review, `ultra`, 5 (major) | The comma rule equates `(x,)` with `(x)`; the spec's rule table prescribed it | Fixed in `fd2836e`: the comma of a one-element tuple is kept (3 fixtures); the spec's row corrected by the log note of 2026-11-27 |
| 1 | review, `ultra`, 6–7 (minor) | Rewrites are not validated (`u32::=u64::` passes); non-`.rs` changes (a feature default, an `include!`d file, `.cargo/config`) end in an unqualified MOVE | Fixed in `fd2836e`: rewrites validated and counted; `MOVE (.rs only); N other files to read`; `Cargo.toml` changes listed; configuration and `include!`d files fail (8 fixtures) |
| 1 | review, `ultra`, 8–9 (minor) | A constant used as a match pattern that loses its import becomes a binding (caught today only by `-D warnings`); a "kept" re-export can publish an item whose old module was private | Fixed in `fd2836e`: the name that stops resolving is reported; effective reach for kept re-exports (2 fixtures) |
| 1 | review, `ultra`, 10 (minor) | Sixteen of 59 rule mutants survive the self-test (among them the split ceiling and three rule-table rules) | Fixed in `fd2836e`: a fixture per surviving mutant; 1 of 89 survives, equivalent (log, 2026-11-27) |
| 1 | review, `ultra`, 11, 15 (nit) | A new `pub mod` that replaces nothing has no ceiling check; the self-test runs whatever rustfmt is on the path | Fixed in `fd2836e`: held to the ceiling, `Move-Allow-Pub:` trailer; the self-test copies `rust-toolchain.toml` |
| 2, 3 | review, `ultra`, 12–14 (nit) | A wrong phrase in a commit message; two ADR notes redirect line citations that were already stale; a stray banner comment in `manifest.rs` | Recorded; the banner goes with the next commit that touches the file |
| — | the skill's pass, outside the range, not verified by the reviewer | `FaultyTable`'s `ApplySink` impl (`rizzdb-txn/src/testing.rs`) does not forward the ordered-index methods; `gce-startup.sh` runs `recovery` only from the `verify` binary | The first is placed in Phase 30a for verification (row 98); the second is by 29a's design for the ratio, and Phase 30b's harness work decides how the loaded arm's absolute time is taken from the plain binary |

- **2026-11-27, incident (coordinator).** A container restart stopped both running agents;
  what was on disk survived. Both tasks were resumed in the one checkout at the same time.
  The tools agent's commit `a75db17` then carried the column-scan agent's staged move
  (twelve files) besides its own two scripts, and was pushed: a move on `main` before its
  pins, inside another commit, without its `Move-Rewrites:` trailer. Repair: `93316fc`
  reverts `a75db17` and `fd2836e` re-commits the two script files alone, both made with
  `git commit-tree` so that the working tree and the staged move stayed as they were. The
  move is then committed on its own by its author. Lesson recorded as decision-log row 99:
  agents sharing a checkout commit through a private index (`GIT_INDEX_FILE`), since a
  path-limited commit still takes what another agent staged.

- **2026-11-27, coordinator: MIR verdicts and one contract clarification.** `check-mir.sh`
  (`645c4f9`) says EQUAL for the fold `f09c316` (21 052 items), the `run.rs` split `83f3d95`
  (6 276), the `manifest.rs` split `7d351ec` (7 027), the `lsm.rs` split `ee4f204` (14 533,
  not reviewed by anyone before this) and the `index.rs` split `29ab08f` (13 771), in all four
  configurations; NOT EQUAL for two commits that are not moves. **The column-scan move
  `252808e` is equal in dev, test and `testing` and differs in release** in 14 bodies of
  `rizzdb_lsm::colscan`, by inlined scopes only: their callees are now in the same crate. With
  MIR inlining off the release build is EQUAL (4 394 items). Accepted, and the spec now says
  that a move between crates is compared in release with inlining off (row 100); the
  optimiser's different choices are a performance matter for the close measurement, which
  re-measures the scans P2's criterion 4 rests on.
- **2026-11-27, coordinator's answers on item 5.** Accepted: the one-line documentation cut
  `b08ed1a` before the move (a link to a private item, which rustdoc refuses once the module
  is public); six scan types public instead of the three the spec named (the public
  signatures use the other three); the `Move-Allow-Pub:` trailer for `colscan` and
  `MergeAllScan`.

Code review, batch 2 (items 4 and 5, and the tools of item 1; fresh agent at `ultra`,
2026-11-27, code at `8b9571a`; local checks only): **no blocking finding in the Rust
commits.** `ee4f204` is location-only by the reviewer's own lexer (205 of 205 leaf items
equal; the only differences are 65 `pub(super)` and 3 trailing commas of rustfmt) and by both
tools; C1–C5 preserve behaviour and their pins pass in the default, tiny and column
configurations; loom 43 of 43. Two blocking and five major findings are in the tools; each
false accept of one tool is reported by the other, and none changes the verdict on a reviewed
commit. The `code-review` skill at `max` again made one pass without fan-out; the findings
below are the reviewer's own or re-verified by it. Not run by the reviewer: the full suite,
the crash campaign, `check-mir` on the cut commits.

| Item | Source | Finding (symbol or file) | Resolution |
| --- | --- | --- | --- |
| 1 | batch 2, 1 (blocking) | `check-move.py` `_heads`: a type name after `mut` (`&mut Guard`), `ref`, `const`, `for` or `as` is never resolved, so a move beside another `Guard` prints MOVE | Fixed in `28a1687`: binders only in pattern position, names after `as` and in `impl … for T` resolved; five must-fail fixtures |
| 1 | batch 2, 2 (blocking) | `check_mir.py` `Mapper._located` masks non-ASCII text beside a location in every string, not only in format templates | Fixed in `72f5527`: masked only in a byte string or dump that is not UTF-8; twin fixtures |
| 1 | batch 2, 3 (major) | `check-move.py` does not resolve the type and trait names of a moved member's `impl` header | Fixed in `28a1687`; three fixtures |
| 1 | batch 2, 4 (major) | A declared prefix rewrite also redirects paths of items that did not move | Fixed in `c78c10a`: a rewrite is accepted per item, against where the commit moved the item; two older fixtures had the rejected shape and were restated, the old shape is a must-fail fixture |
| 1 | batch 2, 5 (major) | The comma before `)` is dropped inside macro invocations (`stringify!(a,)`) | Fixed in `28a1687` |
| 1 | batch 2, 6 (major) | `check_mir.py` false NOT EQUAL: (a) a root-level module leaving a crate that is still built is not crate-qualified on the old side (`0bab2ae`; item 7's Q4 has the same shape); (b) `W::<u8>::c` against `W<u8>::c` for a generic inherent `impl` moved to a child | Fixed in `a935340`; `0bab2ae` is EQUAL with the fixed tool |
| 1 | batch 2, 7 (major) | `check-move.py` rejects a pure move out of a file with an extern-crate glob (prelude and primitive heads "resolved through the glob") | Fixed in `28a1687` |
| 1 | batch 2, 8 (minor) | `check_mir.py`'s header overstates "drop order": a field reorder is seen only where the touched crate constructs the value | Fixed in `72f5527` (header text) |
| 1 | batch 2, 9 (minor) | `check-move.py` passes `edition`, `[profile.*]`, `build`, `rust-version`, `[lints]` changes in `Cargo.toml` | Fixed in `28a1687`; six fixtures |
| 1 | batch 2, 10 (minor) | `check_mir.py`: `--configs ,` prints EQUAL for nothing; `--work` inside the checkout deletes `target/`; a relative `--work` crashes and leaves worktrees | Fixed in `72f5527`; three self-test checks |
| 5 | batch 2, 11 (minor) | `colscan.rs`: `ColumnScanInput`'s public fields let a caller build a torn view; `corrupt` and `zone_of` reach all of `rizzdb_lsm`; `Move-Allow-Pub: colscan` admits a whole module | Fixed in `0babbbb` |
| 5 | batch 2, 12 (minor) | Since C2 the scan and its oracle take the same `ColumnScanInput`, so `scan_equals_merge_all` cannot see a wrong source list | Fixed in `6934bff`; a dropped frozen memtable now fails the test; a reversed frozen order is not observable in rows (suggestion logged) |
| 4 | batch 2, 13 (minor) | `lsm/read.rs` is documented "lock-free readers" but holds `storage_view` and `schema()`; the spec's table says "installs" for `durable.rs`, which holds one of three; `swap_version` sits in `durable.rs` | Module doc corrected in `2a153ad`; the placements stand (each install sits with its operation) and the spec's table is read that way |
| 5 | batch 2, 14 (minor) | `AGENTS.md` says `check-mir.sh REV` must pass, and `252808e` passes only with `--no-mir-inline` (row 100); the item 5 row still says "pending"; C4 made six types `pub`, not three; C1 has no passing verdict of either tool | `AGENTS.md` and the row corrected in `4350e73`; C1 is a cut (its evidence is reading and tests), `check-mir` is re-run on it after finding 6a's fix for the record. Row 100 refines a check that row 98 added under delegation; it changes no P3 exit criterion; reported to the user in the phase-close report |
| 1 | batch 2, 15 (minor) | `count-lines.sh`: `#[cfg(test)]` followed by a multi-line attribute counts as production; an unlisted file under a listed test directory is silently production; an `awk` failure exits 1 silently | Fixed in `24e3bf9`; an unlisted file under a test directory is an error; totals unchanged |
| 4 | batch 2, 16 (nit) | Four `pub(super)` are needed only by `lsm/tests.rs` | Accepted: a `cfg`-dependent visibility would be worse than a `pub(super)` inside one module |
| 5 | batch 2, 17 (nit) | The slot and probe lints of `check-disallowed.sh` scan `crates/rizzdb-txn/src`; `colscan` left that scope | Slot lint's scope extended in `9a2d29c`, with a scope check; the probe lint is gone (`ce96619`) |

Tool fixes for the second code review's findings 1–10 (2026-11-27; delegated agent, tools only,
local checks). Commits: `a935340` (check-mir, finding 6), `c78c10a` (check-move follows
re-exports of moved items, for item 7's Q4, with finding 4), `28a1687` (check-move, findings 1, 3,
5, 7, 9), `72f5527` (check-mir, findings 2, 8, 10 and the Q1 and Q4
location-only differences; committed locally with this note, pushed when the coordinator opens
pushing). The push of `c78c10a` carried the item-7 agent's Q1–Q3 commits to origin before Q1
had a MIR verdict, and the push of `28a1687` carried Q4 (`e59ccf2`) and `af87405` before Q4
was cleared: both followed the instruction to push HEAD (decision 101; the hold on pushing
arrived after the second); nothing was undone.

| Finding | Fix | Fixtures (self-test) |
| --- | --- | --- |
| 1 | `_heads`: a binder (`let`, `mut`, `ref`, `const`, `static`, `for`) binds the next name only in pattern position: not after `&`, `*`, `&&`; not `let Guard(x)` (a path pattern); `for` only when an `in` follows before `{` (not an `impl … for T` header). Names after `as` are resolved | must fail `heads_mut_param_other_type`, `heads_const_ptr_other_type`, `heads_as_other_type`, `heads_let_pattern_other_type`, `heads_impl_for_other_type`; must pass `heads_mut_param_same_type` |
| 2 | `Mapper._located` masks piece headers only in a byte-string constant or allocation dump that is not UTF-8 (a compiled template); a `&str` is compared as is | NOT EQUAL `utf8_text_beside_a_location_changed`; EQUAL `utf8_text_beside_a_location_moved` (a `&str` and a format template with non-ASCII text beside `file!()`) |
| 3 | The names of a moved member's `impl` header (type, trait; the block's own generics bound) are resolved in old and new scope | must fail `impl_member_to_other_types_block`, `impl_trait_block_to_other_type`; must pass `impl_trait_block_to_same_type` |
| 4 | A rewrite never moves an item: old definitions are expected where the commit moved them (else at the old path), new names followed through re-exports; each application of a rewrite in code is checked per item (`NEW::X` names the moved item; `OLD::X`, if it still resolves, names it too) | must fail `rewrite_redirects_unmoved_item`, `integration_test_rewrite_to_unmoved_copy`; must pass `rewrite_per_item_moved`. `integration_test_import_reordered` and `bin_import_reordered` kept `zeta` beside its folded copy and rewrote only the import site (finding 4's shape): they now fold in the same commit; the old shape is the new must-fail fixture |
| 5 | `norm_commas` keeps every comma inside a macro invocation (`name!(…)`, `[…]`, `{…}`) | must fail `macro_comma_dropped`; must pass `macro_comma_kept` |
| 6 | (a) each side qualifies local paths by its own tree's root-level names; `TestFn` joins the test-crate types made `::test::` (the one difference left on `0bab2ae`); (b) a call into a generic inherent `impl` outside its type's module gets the turbofish | EQUAL `generic_impl_to_child`, `root_module_to_other_built_crate` (with tests) |
| 7 | A name that resolved only through a glob of an outside module may now resolve to nothing the script reads when it is a primitive, a lower-case path head (extern crate) or a prelude name; not `Result` beside a glob of a module with a `Result` of its own | must pass `extern_glob_pure_move`; must fail `extern_glob_result_becomes_prelude` |
| 8 | Header: statement drop order is seen; a reordered field only where a built body constructs the value, not where it is only dropped (drop glue is not printed), not in dependents (not built) | documentation |
| 9 | `package.edition`, `rust-version`, `build`, `[lints]`, `[profile.*]`, `[workspace.package]` `edition`/`rust-version`, `[workspace.lints]` changes fail (inherited values by what they inherit); a file moved across packages needs the same effective `edition`, into a created package also the same `rust-version`, `build`, `[lints]` | must fail `cargo_edition_changed`, `cargo_rust_version_added`, `cargo_build_script_named`, `cargo_profile_added`, `cargo_lints_added`, `cargo_workspace_lints_added` |
| 10 | `--configs` with no configuration exits 2; `--work` is resolved against the caller's directory and refused inside the checkout | `cli_empty_configs`, `cli_work_inside_checkout` (the caller's `target/` stays), `cli_relative_work_from_subdir` (no worktree left) |
| Q4 | Re-exports of moved items (coordinator): a rewrite's target may hold the items through a re-export; a glob of a module that moved whole, in the module that declares it now, no wider than a `pub` item of the old module reached; an old glob followed by the moves; a `mod` line removed whose file went to a declared module of another crate passes when the old parent keeps no name for it; a macro-made item is the moved one when reached through a glob of the module it moved to. In passing: a `mod` declaration's visibility was stored `pub ( crate )`, which `reach` read as public | must pass `ast_module_to_crate_root_glob` (moved tests' `use super::*`, a macro-made item); must fail `ast_reexport_shadowed_by_other_item`, `ast_root_glob_of_unmoved_module`, `ast_moved_file_new_glob`, `ast_root_glob_widens` |
| Q1 | check-mir: a module that becomes a new crate's root is mapped to it (by the `Move-Rewrites` seed); an item at a crate root is qualified in its own header (`const SEED_VAR:`) | EQUAL `module_becomes_crate_root`; NOT EQUAL `module_becomes_crate_root_const_changed` |
| Q4 | check-mir, four location-only kinds the move's author reported: a renamed file's module maps to the renamed file's module (old gone, new new); a macro-made function printed through a glob re-export (`rizzdb_query::sum`) is resolved to the macro's module only when the printed module has no such name and exactly one workspace glob whose file defines a macro and passes the name to an invocation; `{closure@PATH::{closure#N}}` of a workspace crate is `{closure}`; the run's own target directory in a string (`CARGO_BIN_EXE_x`) is `<target>` | EQUAL `module_renamed_into_other_crate`, `macro_made_fn_through_glob`, `closure_of_other_crate`, `bin_exe_path_in_test`; NOT EQUAL twins `module_renamed_onto_existing_module`, `macro_made_fn_through_glob_body_changed`, `closure_of_other_crate_changed`, `bin_exe_path_beside_changed_text` |

Run against the tool before each fix, every new must-pass (EQUAL) fixture failed and every
must-fail (NOT EQUAL) fixture of a new rule passed, except three kept as regression guards that
the old tool already rejected for another reason (`extern_glob_result_becomes_prelude`, the
three `ast_` must-fail cases other than `ast_root_glob_widens`) and the check-mir reexport pair,
which does not make rustc print the re-export path (that step was verified on `e59ccf2`: its
`query` test prints `rizzdb_model::count`). All earlier fixtures pass: check-move 120 cases,
check-mir 40 (both run by `scripts/check-scripts.sh`, which passes, shellcheck included).
Finding 8's text was checked against the reviewer's probes: a field reorder is NOT EQUAL where
the crate constructs the value (`m3a`) and EQUAL where only a dependent constructs it or the
value is only dropped (`m3b`, `m3c`).

Verdicts re-run with the final tools:

| Commit | `check-move.py` | `check-mir.sh` |
| --- | --- | --- |
| `f09c316` | NOT A MOVE, the one accepted `pub mod memtable` line (unchanged) | not re-run |
| `83f3d95`, `7d351ec`, `29ab08f` | MOVE (.rs only) | not re-run |
| `ee4f204` | MOVE (.rs only, 2 files) | EQUAL (14 533 items, 1 crate × 4) |
| `ff2c632` | MOVE (.rs only, 1) | EQUAL (13 771 items, 1 crate × 4) |
| `252808e` | MOVE (.rs only, 4) | EQUAL with `--no-mir-inline` (20 843 items, 2 crates × 4) |
| `0bab2ae` (C1, a cut) | NOT A MOVE, 7 differences (unchanged) | EQUAL (20 809 items, 2 crates × 4); 337 differences before finding 6a, 1 (`TestFn`) after it |
| `03c08b9` (Q1) | MOVE (.rs only, 9) | EQUAL with `--no-mir-inline` (35 961 items, 10 crates × 4); 5 differences before |
| `e59ccf2` (Q4) | MOVE (.rs only, 5) | EQUAL with `--no-mir-inline` (13 191 items, 12 crates × 4); 52 differences before |

Adversarial cases: both sets of the first review (`rev13/adv.py`, `adv2.py`, with the cargo
probes stubbed) give the same verdicts as before (23 and 49 cases). Of the second review's
75 `check-move` cases (`r45/att`), every case it expected to be rejected is rejected, now including
accepted findings 1 (`n5c`, `n5d`), 3 (`n5`, `n5b`, `n5e`), 4 (`n9`), 5 (`n6c`) and 9
(`n11a`–`n11d`; `n11d`, a `[lints]` table, was marked "accept" by the reviewer and now fails by
finding 9), except `n4b` (a method call resolved through a trait in the destination scope,
which `check-move.py` documents as not resolved; `check-mir` covers it) and `n8` (a broad
`Move-Allow-Pub`, finding 11, with item 8). The pure move out of an extern-glob file (`c0g`)
is now MOVE. `f09c316` keeps its accepted verdict (NOT A MOVE, the one `pub mod memtable`
line); `n3b` (a `cfg` moved from an item to its new `mod` line, marked "accept") stays NOT A
MOVE, as before. Not run: `check-mir` on `f09c316`, `83f3d95`, `7d351ec`, `29ab08f` with the
final tool, the reviewer's `check-mir` probe set beyond `m3` and `x16`.

Code review, item 8 and the batch 2 fixes (fresh agent at `high`, 2026-11-27, code at
`eb0206a`; local checks only): **no blocking or major finding.** `ce96619` changes no
behaviour: the 36 forwarding methods equal their targets in name, receiver, parameters,
return type and `cfg`; `Table`'s field order and every call site's clones and borrows are
unchanged; no path leads from a `Table` to `&LsmAuthority`; every delegate has a caller. The
reviewer's mutations of `column_scan_input` (active memtable, each frozen memtable, the
version dropped) each fail `scan_equals_merge_all`. Its own run: fmt, both clippy commands,
`check-disallowed.sh`, the fast profile 1 280 of 1 280, `check-scripts.sh`. Not run by the
reviewer: the full checks.

| Item | Source | Finding (symbol or file) | Resolution |
| --- | --- | --- | --- |
| 1 | item 8 review, 1 (minor) | `count-lines.sh` still counts a test module as production for: an unbalanced `[` or a `]` inside an attribute's string, a multi-line `#[cfg(all(test, …))]`, and an unlisted file under a `tests/` directory | Fixed in `a7b3e5b`; six self-test cases; totals and all 245 per-file counts unchanged |
| 5 | item 8 review, 2 (minor) | `ColumnScanInput::new` takes any root and any closure, so a torn input can still be built from outside; the doc and `0babbbb`'s message say more than is enforced | Fixed in `1695172`: the doc says what is enforced (the struct literal is gone; the closure must read only the root it is given). A trait for the root is not added: one caller, and P3 adds no surface |
| 5 | item 8 review, 3 (minor) | The coordinator's brief said the hold drops last; in the code `_hold` is the first field and drops first, as its own doc says (the sources hold their own run handles) | No change: the brief was wrong, the code and its doc agree, and batch 2's row above ("on an error in `new` the sources drop before the hold") is corrected by this row |
| 5 | item 8 review, 4 (minor) | The slot lint's scope pins two `colscan` paths by hand | Fixed in `6ef9451`: 107 files scanned, no hit; a plant in `compact.rs` is caught |
| 5 | item 8 review, 5 (minor) | `6934bff`'s message overstates: the old test already compared with the reference, which never used `column_scan_input`; the oracle still shares `ColumnScanInput::new`, `column_positions` and the format with the scan; the unit test no longer goes through the `MERGE_ALL` switch (the integration tests do) | Recorded here; no code change |
| 5 | item 8 review, 6 (minor) | The order of frozen memtables is not observable (both scans pick by timestamp), yet the docs say "newest first" as a requirement | Not changed: the claim is false as written. Both scans replace the best entry only on a strictly newer timestamp, so on an equal `(sequence, ts)` the first source in index order wins. The docs keep "newest first" as a requirement. Whether two sources can hold one `(sequence, ts)` with different contents, and a test that pins the order if they can, goes to Phase 30a (triage table) |
| 8 | item 8 review, 7–8 (nit) | ADR 0024's amendment does not say that a per-use justification is no longer demanded, and omits `TableProbe::lsm` from the places that name `LsmAuthority` | Fixed in `58ea375` |
| 5 | item 8 review, 9 (nit) | `MergeAllScan::new` is `pub` with no caller outside the crate | Fixed in `1695172` |
| 8 | item 8 review, 10 (nit) | `LsmHooks` repeats `trees` and `flush_oldest` of `LsmStorage` | Accepted: `lsm_flush` reached `flush_oldest` through the probe before; collapsing the two is not a forwarding change |

Code review, batch 3 (items 6 and 7; fresh agent at `ultra`, 2026-11-27, code at `eb0206a`;
local checks only): **no blocking finding; the move and split commits change no behaviour**
by both tools and by the reviewer's own token-level comparison (`29ab08f`: 222 items before,
223 after, the extra one a repeated `impl IndexWriter` header; all 29 added visibility
keywords needed, each removed alone breaks a build; imports keep `crate::sync` against `std`;
`ff2c632`: 61 items each side). **Q4's MIR verdict is confirmed independently of the rule
that had no fixture (rows 101 and 102):** in the ten `query` tests `count`, `sum`, `min`,
`max` and `avg` are bare calls resolved by one file-level `use`, before to
`rizzdb_core::query`, after to the root glob of `ast`, whose `agg_builders!` text is
byte-identical. The reviewer's verdicts at `eb0206a`: `29ab08f`, `ff2c632` MOVE and EQUAL;
`03c08b9`, `e59ccf2` MOVE and EQUAL with `--no-mir-inline`; the cut `1ce790d` EQUAL (156
items each side, one path changed). Public API (rustdoc item lists): `rizzdb-txn`, `rizzdb-lsm`,
`rizzdb-log` unchanged; nothing exported beyond the spec. Test names: 1 335 → 1 336, every
difference explained. Loom 43, no model or query crate in the loom build. The `code-review`
skill at `max` again made one pass; its 13 findings were reproduced by the reviewer. Not run
by the reviewer: the full tier; `check-mir` with inlining on for the two cross-crate moves.

| Item | Source | Finding (symbol or file) | Resolution |
| --- | --- | --- | --- |
| 1 | batch 3, 1 (major) | **Both tools accept a behaviour change**: the resolver they share ignores `cfg` on `use` lines and cannot see macro-made items, so a `cfg`-gated re-export beside a macro-made item of the same name resolves to the moved item (variant A: caught only by release with inlining; variant B, `cfg(loom)`: caught by nothing). `e59ccf2` does not have the shape | Fixed in `d8a6f9d`, with a rule other than the one first asked for (row 103): the literal rule (any `cfg`-gated `use` or module-level macro makes every name of the module unresolved) rejected seven real moves. A name bound unconditionally and explicitly is that binding; otherwise it has **every** binding some configuration may give it, and old and new must agree on the whole set; a macro the tools cannot read (`include!`, a foreign or path-qualified one) makes the name unresolved, which passes only at the same place on both sides. Both variants are must-fail fixtures in both tools. Cross-crate moves also run `--inlined-release-report` (row 103): Q1 0 differences, Q4 4, explained in the implementation notes |
| 1 | batch 3, 2 (minor) | `check-move.py` alone prints MOVE when a macro-made item shadows a glob re-export (`check-mir`: NOT EQUAL) | Fixed in `d8a6f9d` (`q4t_glob_shadowed_by_macro`) |
| 7 | batch 3, 3 (minor) | The spec's item 7 row still says the MIR verdicts are pending | Fixed in `10a70a1` |
| 1 | batch 3, 4 (minor) | Seven more `check-move.py` gaps (a path in an `impl` member whose head also starts the header's path; a brace-group `use` in a function body; `&'a mut T`; a method between two `impl super::Guard` blocks; a comma in a `macro_rules!` matcher; a prelude-named variant through a glob; another edition through an in-place edit); `check-mir` reports the first five | Fixed in `0fbe418`: a–e each with a must-fail fixture that gave MOVE before; f is a compile error (no change); g is documented in the header as a limit |
| 1 | batch 3, 5 (minor) | `check-move.py` prints NOT A MOVE for a correct commit that combines a re-exported module move with an item moved inside another crate (`check_rewrites()` runs before partners exist) | Fixed in `0fbe418` (`rewrite_plus_item_move_in_other_crate`) |
| 1 | batch 3, 6 (minor) | `check_mir.py` masks changed text in a format template that also holds a path | Fixed in `90459db`: a template is parsed piece by piece and only length bytes are masked (`template_text_beside_a_location_changed`) |
| 7 | batch 3, 7 (minor) | `tests/seed` is outside two lint lists of `check-disallowed.sh` and the dirty check of `crash-campaign.sh` that covered its code as `tests/model/src/seed.rs` | Fixed in `1137cef`; a planted `ProjectionDef` and a planted `raw_parts_mut` under `tests/seed/src` are each reported |
| 7 | batch 3, 8 (nit) | The new model-use lint misses a use between two `'"'` char literals and after a multi-line string's closing quote | Accepted: contrived; the lint guards against an ordinary import |
| 7 | batch 3, 9 (nit) | `AGENTS.md`'s `for` loop over the single-crate checks returns the last status only | Fixed in `1d11f97` |
| 7 | batch 3, 10 (nit) | `rizzdb-query/src/ast.rs`'s module doc still describes result sets and "evaluation elsewhere" | Fixed in `14418b5` |
| 7 | batch 3, 11 (nit) | `1ce790d`'s message says the script "refuses to check" the file; it reports six differences, all consistent with a re-homing | Recorded here; the message stands |
