---
id: ISS-marh
title: "Handle deleted working-tree files cleanly in xtask count-lines"
status: planned
priority: P2
depends: []
created: 2026-12-18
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
