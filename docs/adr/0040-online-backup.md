---
id: ADR-0040
title: "Online backup: a held manifest, exported immutable files and a sealed WAL tail"
status: accepted
created: 2026-11-22
amended-by: [ADR-0051]
note: "(Phase 26b); amended: the export always copies; amended in Phase 29a (`BackupOptions.mode`, `linked_bytes` removed); amended in Phase 30a (a failed cleanup may leave a complete backup)"
issues: [ISS-tnbh, ISS-jqcp]
---

# ADR-0040 — Online backup: a held manifest, exported immutable files and a sealed WAL tail

- **Status:** Accepted (2026-11-22, with the Phase 26 spec; revised after the Phase 26 spec's review rounds 1–2, 2026-11-22)
- **Audit (2026-11-26):** Amended: the export always copies (P2 decision log rows 41, 60). The body below is the decision as accepted; what no longer
  holds is listed in [Amendments (ADR audit, 2026-11-26)](#amendments-adr-audit-2026-11-26).
- **Amended:** 2026-11-26, Phase 29a: `BackupOptions.mode` and `BackupReport.linked_bytes`
  are removed ([Amendments (Phase 29a)](#amendments-phase-29a-2026-11-26)).
- **Amended:** 2026-11-27, Phase 30a item 5: a failed backup's cleanup stops at a failed
  barrier, so it may leave a complete backup behind; no barrier when the manifest was never
  created ([Amendments (Phase 30a)](#amendments-phase-30a-2026-11-27)).
- **Date:** 2026-11-22
- **Phase / spec:** [phase-26-operations-base](../archive/phases/phase-26-operations-base.md) (Phase 26b)
- **Related:** ADR-0012 and ADR-0036 (manifest), ADR-0018 (WAL retention), ADR-0023 (sealing the WAL),
  ADR-0038 (lock and export); README invariants 2, 3 and 6; architecture review P11

## Context

README invariant 6 names backups among the things compaction and GC must never discard data for,
but RizzDB has no backup. A database is a manifest, immutable files (runs, `.sys`, `.idx`, `.tbl`)
and WAL segments. Segments are append-only and never reused once sealed (P2 decision log row
36(b)). Copying the directory while the engine runs would race with cleanup, which deletes files
as soon as an install stops referencing them. It would also race with the active segment's
appends.

RocksDB's checkpoint disables all file deletions, lists the live files, links the immutable ones
and copies the manifest and WAL up to known sizes (`utilities/checkpoint/checkpoint_impl.cc:480`,
`:733-742`). SQLite's online backup copies pages and restarts when the source changes.

## Decision

1. **`Engine::backup(dest, options) -> Result<BackupReport>`** writes a database into a separate,
   empty `dest` and takes `dest`'s lock for the duration. `Engine::open(dest)` recovers it to
   exactly the commits at or below the backup's timestamp `T`.
2. **Hold, then seal.**
   - Under the manifest mutex, the checkpointer creates a `FileHold` on its current manifest `M`.
     While the hold lives, cleanup deletes no file `M` references and no WAL segment
     `M.min_replay_from` needs.
   - Then a spare segment is made ready outside every lock, as a best effort: a concurrent
     rollover can take it, and the simulated file system makes none. Without a spare, the seal
     creates its segment inside the section, as any such rollover does. Inside the commit section, the WAL is
     sealed: the current segment is synced, and the spare is renamed into the next segment and
     synced, with a directory sync. That is three syncs and a rename; without a spare, also a
     create and a zero-fill.
   - `T` is the sealed segment's last timestamp. If the current segment holds no frames, nothing
     is sealed, and `T` is the WAL's `appended_through`: every frame at or below it is already
     in sealed segments.
   - The hold comes first, so every component of `M` has `replay_from ≤ T`. A manifest taken after
     the seal could hold a flush above `T` without the WAL records of the same commits, which
     breaks atomic publication in the restore (invariant 2).
3. **Export** every file `M` references at its recorded length, and every sealed segment from the
   one holding `M.min_replay_from + 1` through `T`, with `Vfs::export` (a link where possible).
   Then `dest.sync_dir()`. The source is listed once, for the segments.
4. **The manifest last:** `dest` gets a v8 snapshot of `M` with a fresh salt, synced, followed by
   `dest.sync_dir()`. A backup interrupted earlier leaves no valid manifest: `open` refuses it
   with `ManifestMissing`, and a new backup into it with `DatabaseExists`. The operator deletes
   such a directory. On an error without a crash, the backup drops the hold and removes what it
   created.
5. **Holds, not a deletion switch.** Only `M`'s files and WAL are kept. Files retired during the
   backup are deleted by the first cleanup after the hold drops. Several backups may hold at
   once.

## Alternatives considered

- **Disable all deletions** (RocksDB). It is simpler, but every compaction input of a long backup
  stays on disk. A hold keeps only the files the backup needs.
- **Copy the active segment up to its durable length** instead of sealing. This saves one segment
  and one sync in the commit section, but it reads a file under concurrent appends and needs the
  WAL's durable length published together with its segment name.
- **A staging directory renamed into place** (RocksDB). The `Vfs` is flat and has no directories;
  writing the manifest last gives the same all-or-nothing result.
- **A logical dump** (rows at a snapshot). It is portable, but it is O(data) CPU and gives no
  physical copy of the persisted indexes.

## Consequences

- A backup costs one hold of the commit section (three syncs and a rename) and one extra WAL
  segment, plus O(files) link or copy operations outside every engine lock but the manifest
  mutex's short holds.
- A test comparing a restore with the source at `T` must pin a snapshot before the backup, so
  that `read_at(T)` stays above the version horizon.
- Disk usage grows during a backup by the files its hold keeps. The report states it.
- Restore is ordinary recovery; there is no separate code path.
- Incremental and point-in-time backups, and backups to object storage, are not provided. An
  incremental backup could reuse holds and the edit log (ADR-0036) later.

## Amendments (ADR audit, 2026-11-26)

Every ADR was checked against the code on `main` and against later ADRs (P2 decision log row 72).
The body above is unchanged. What it says that is no longer true:

- The export is always a copy, never a link (decision 3 and the consequences); `BackupReport.linked_bytes` is always 0 (P2 decision log rows 41, 60).
- Known cost: each backup exports one full preallocated 4 MiB WAL segment (rows 42(b), 55); the trim is P4 Phase 32.

## Amendments (Phase 29a, 2026-11-26)

### 2026-11-26, Phase 29a: export mode and linked bytes removed

With ADR-0038's amendment of the same date ([Phase 29a spec](../archive/phases/phase-29a-deletion.md),
"Vestiges"; work item 4): `BackupOptions` has no field (`mode` is gone; the struct stays, so
`Engine::backup(dest, options)` keeps its signature), and `BackupReport.linked_bytes` is gone:
`copied_bytes` counts every byte the backup wrote. The bench's `backup` subcommand loses its
`--copy` flag and its "linked" figures (`gce-startup.sh` drops the flag in the same commit).

## Amendments (Phase 30a, 2026-11-27)

### 2026-11-27, Phase 30a item 5: the cleanup stops at a failed barrier

Decision 4's "on an error without a crash, the backup drops the hold and removes what it
created" holds only while the manifest's removal is durable. The cleanup removes the manifest
first and syncs `dest`; if that removal or that `sync_dir` fails, it removes nothing else
([Phase 30a spec](../archive/phases/phase-30a-review-defects.md), item 5): the manifest may survive, so
its files stay. A failed backup may then leave a complete backup behind, which `open` recovers
to its `T`; after a crash the directory may instead hold no manifest (an interrupted backup).
A manifest that was never created (its `create` failed) counts as removed.

### 2026-11-27, Phase 30a batch A review, finding 3: no barrier without a manifest

The barrier above is needed only when a manifest may exist. When the manifest's `create`
failed, no file can hold its snapshot (at most an empty one, which `open` skips as torn), so
the cleanup removes that name best effort and then every data file, whatever `sync_dir` and
`exists` return. A destination that holds a manifest is still always a complete backup.

### 2026-12-09, ISS-tnbh, ISS-jqcp (ADR-0051)

Because direct-run `Engine::bulk_load` (`ADR-0051`) installs a checkpoint at `t0 + 1` and
advances the WAL watermark without writing a WAL frame for `t0 + 1`, an active backup hold
(`BackupPoint::Held` through `BackupPoint::Sealed`) cannot straddle a direct `bulk_load` without
breaking recovery from the held manifest + WAL tail. Direct `bulk_load` must fall back to
WAL-logged `bulk_load_batched` while a backup hold is active (or serialize against backup steps
2–3; fix tracked in `ISS-q8k5`).
