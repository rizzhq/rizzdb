---
id: ISS-0071
title: "Database directory creation: a concurrent create and foreign entries"
status: done
closed: 2026-12-06
priority: P0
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

## Behavior

- **A failed directory creation removes nothing.** `StdVfs::new` (`create_dir_durable`)
  no longer removes the levels it made when a later level or a parent's sync fails: a
  concurrent creator of the same path whose `create_dir` found those levels made, and who
  returned `Ok`, keeps its directory. The syncs the failed call did not reach are owed
  instead, in the process: the next call whose path lies below an owed directory syncs it
  too, after its own, so a retry in the same process still makes every level's entry
  durable (as the removal did). A retry in another process syncs the parent of the
  directory only, as before for a process that died: an ancestor the failed call made may
  stay unsynced (the residual already accepted and documented on `StdVfs::new`). A failed
  call can now leave an empty directory behind.
- **`create` refuses a directory holding an entry no engine makes.** A new `Vfs::list_other`
  lists the entries that are not regular files (sub-directories, symbolic links, special
  files; none by default, forwarded by the wrappers); the bootstrap fails with
  `DirectoryNotEmpty` naming the first one, before anything is removed, as it does for a
  foreign file. A symbolic link is refused whatever its name or target.
- Recovery's removals were already narrowed before this issue was taken (the temporary
  name of a P0 checkpoint only, a spare of the exact shape `wal-spare-<n:020>.spare`): no
  other `.tmp` or `wal-spare-` name is touched. The names an interrupted `create` leaves
  are one list (`is_create_leftover`), which the bootstrap's check and removal share.

## Tests

- `rizzdb-log` `vfs::tests`: `a_failed_creation_leaves_a_concurrent_creator_s_directory`
  (the other creator in the probe seam, inside the failing creator's sync after it made the
  levels, and 200 rounds on two threads: after an `Ok` the directory is there),
  `a_failed_creation_owes_the_syncs_it_did_not_reach`,
  `a_retry_after_a_failed_parent_sync_syncs_the_parents_again`,
  `create_dir_durable_syncs_each_created_directory_s_parent`,
  `a_path_with_dot_components_is_created`.
- `rizzdb-txn` `dir_lock::create_refuses_a_directory_holding_a_sub_directory_or_a_link`: a
  sub-directory, a link to a directory and a link named `MANIFEST-1`, each refused with
  its name and left in place; `create` succeeds once they are gone.

## Outcome

- Delivered as specified, by "no cleanup" (the issue's first way): a lock around the
  creation cannot be taken across processes before the directory exists. The retry's
  durability is kept in the process by the owed syncs.
- Gates: fmt, both clippy forms, check-disallowed, records check; the full checks run on ISS-0070 and ISS-0071 together: nextest 1639 passed, doc tests, the differentials in release, release clippy, rustdoc with all features, the column-primary run; the tiny-LSM run fails only `compact_table_rewrites_flushed_runs_into_larger_row_groups` (ISS-0080). Not run: loom, `check-bench-plain.py`, the per-crate checks, rustdoc without features.
