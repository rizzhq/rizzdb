# Phase 29b log

Spec: [phase-29b-crate-boundaries.md](../phase-29b-crate-boundaries.md). Every claim rests on
**local checks only** until GitHub Actions starts jobs again (row 81).

## Implementation notes

- **2026-11-26, inputs.** The spec was written from a read-only design study of the code at
  `910bbdc` (moves M1–M6, their order, the cuts each needs).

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
