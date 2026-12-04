---
id: ISS-0071
title: "Database directory creation: a concurrent create and foreign entries"
status: planned
priority: P2
milestone: MS-0006
depends: []
created: 2026-12-04
---

# ISS-0071 — Database directory creation: a concurrent create and foreign entries

## Goal

Two gaps in how the engine owns its database directory:

- `create_dir_durable` (`rizzdb-log/src/vfs.rs`) removes the directory its own `create_dir`
  made when a later step fails. A concurrent opener whose `create_dir` found that directory
  already made returns `Ok` on a directory the failing call then removes (a reviewer's race
  probe: 456 of 2 000 rounds after `8610575`, 1 744 before). Only no cleanup, or a lock
  around creation, closes it.
- Recovery removes any `*.tmp` and any `wal-spare-*` name in an opened directory, while
  `create` accepts a directory that holds sub-directories or symlinks (`StdVfs::list` shows
  regular files only). One definition of "the engine's leftover", shared by `create` and
  `open`, would close both.

When the issue closes, a concurrent create never reports success on a directory that is then
removed, and `create` refuses a directory holding anything that is not the engine's own.

From the suggestion box (2026-11-27, 2026-11-28).
