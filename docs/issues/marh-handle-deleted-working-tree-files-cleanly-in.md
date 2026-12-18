---
id: ISS-marh
title: "Handle deleted working-tree files cleanly in xtask count-lines"
status: done
priority: P2
depends: []
created: 2026-12-18
closed: 2026-12-18
---

# ISS-marh — Handle deleted working-tree files cleanly in xtask count-lines

## Goal

`cargo xtask count-lines` enumerates tracked files via `git ls-files` and fails with a missing-file
I/O error whenever a tracked source file has been deleted in the working tree before `git rm`,
interrupting `scripts/check-closeout.py --pre-push`.

When this issue closes:
- `cargo xtask count-lines` excludes working-tree-deleted files (or skips entries returned by
  `git ls-files --deleted`) while keeping explicit missing/unreadable path error handling for
  direct callers (`count::tests::a_missing_or_unreadable_file_is_an_error`).
- Unit tests cover working-tree-deleted tracked files in `tools/xtask`.

## Outcome

- Extracted `tracked_rust_files` in `tools/xtask/src/count.rs` to filter out entries returned by
  `git ls-files --deleted -- crates/*.rs` before calling `count_tree`, so working-tree deletions
  made before `git rm` no longer fail `cargo xtask count-lines` or `--pre-push`.
- Preserved direct `count_tree` missing-file error reporting
  (`count::tests::a_missing_or_unreadable_file_is_an_error`) and added
  `count::tests::working_tree_deleted_files_are_excluded_from_tracked_listing` covering a live git
  working tree with a deleted tracked `.rs` file.
- Verified with `cargo nextest run -p xtask --profile ci` and `./scripts/check-closeout.py --pre-push`
  (all 14 steps passed).

