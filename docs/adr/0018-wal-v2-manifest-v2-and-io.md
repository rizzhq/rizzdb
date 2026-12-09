---
id: ADR-0018
title: "WAL format 2, manifest v2 and storage I/O"
status: accepted
created: 2026-11-02
superseded-in-part-by: [ADR-0023, ADR-0036]
amended-by: [ADR-0029, ADR-0035, ADR-0038]
note: "amended in Phase 29a (one format check)"
issues: [ISS-0144]
---

# ADR-0018 — WAL format 2, manifest v2 and storage I/O

- **Status:** Accepted (WAL format 2 and storage I/O parts with the Phase 9 spec; manifest part with the Phase 13a spec, 2026-11-03, amendments below)
- **Audit (2026-11-26):** Superseded in part by ADR-0023, ADR-0036; amended by ADR-0029, ADR-0035, ADR-0038. The body below is the decision as accepted; what no longer
  holds is listed in [Amendments (ADR audit, 2026-11-26)](#amendments-adr-audit-2026-11-26).
- **Amended:** 2026-11-26, Phase 29a: manifests, WAL segments and record payloads of another
  format, and manifest-less directories (the Phase 19 note no longer holds; [Amendments (Phase
  29a)](#amendments-phase-29a-2026-11-26)).
- **Date:** 2026-11-02
- **Phase / spec:** P1 (RFC 0001 section 8.6, questions 6 and 10)
- **Related:** amends ADR-0002, ADR-0011, ADR-0012

## Context

The P0 WAL leaves a known limitation (a crafted value can form a valid frame inside a torn
tail, so a database may refuse to open). Persisted representations and two authorities need a
manifest that names several components with their own replay points. Data larger than memory
needs block reads from real files.

## Decision

### WAL format 2

- **Segment header:** magic `NXWAL\0\0` + format byte (`\x01` or `\x02`), `first_commit_ts:
  u64`, and in format 2 a `salt: u64` and a `header_crc: u32` (28 bytes; format 1 headers stay
  16 bytes). The format byte selects the layout; a database writes only format 2 and reads
  both.
- **Frame:** `len: u32 | crc: u32 | payload`, with `crc = crc32c(salt_le ‖ len_le ‖ payload)`
  in format 2. A frame is valid only with its segment's salt, so a crafted value forms a valid
  frame only with probability 2^-32 for an attacker who cannot read the WAL (closes the Phase 1
  known limitation in practice).
- **Salt** from the `Vfs` random source: OS randomness for real files, the seeded RNG in
  `SimVfs` (amends ADR-0011).
- **Record kinds are versioned** (`kind: u8`, `kind_version: u8`), so physical records could be
  added without a format 3.
- **Invalid headers:** a header that is too short, has an unknown format byte or (format 2) a
  `header_crc` mismatch is a torn empty segment only in the **last** segment and only if every
  byte after the header area is zero (the writer syncs the header before appending a frame);
  otherwise it is WAL corruption. A format byte of 1 on a header whose first 28 bytes carry a
  valid format 2 `header_crc` when byte 7 is read as 2 is a corrupted format 2 header, also WAL
  corruption. Without a manifest, a segment with such a non-torn invalid header counts as data,
  so the directory is not mistaken for an empty one.

### Manifest v2 and components

- The manifest lists **components**, each with its files and `replay_from` (its files hold all
  its state up to that commit):
  - the **system component**: the catalog history and `next_txn_id`, checkpointed at every
    checkpoint (it is small);
  - one **authority component per table**: rows, key index, `next_sequence`;
  - **persisted representation components** (ADR-0022).
- The manifest records `next_file_id`; every data file is named by a file id. At recovery,
  files with ids below `next_file_id` that the chosen manifest does not reference are orphans,
  deleted after recovery's own checkpoint (this covers compaction outputs never installed);
  files with higher ids belong to a torn newer manifest and are left and reported, as in P0.
- One checkpointer writes manifests (ADR-0012); compactions and representation checkpoints go
  through it.

### Recovery v2

1. Load the newest valid manifest; recover the system component (catalog history), then each
   component from its files.
2. Replay the WAL from the minimum `replay_from + 1`, contiguous from there. Each record goes to
   the system component (catalog records, with `catalog_version` checks against the recovered
   catalog history) and to every component whose `replay_from` is below its timestamp.
3. Rebuild components marked `rebuild-required` (derived representations only).
4. Re-persist: checkpoint every component that replayed records, create a fresh WAL segment
   (as P0's step 4), then clean up orphans.

### Upgrade and replay details

- A P0 database (manifest v1 naming one `DurableState` checkpoint) opens as a system component
  plus one reference authority component per table, all with `replay_from = checkpoint_ts`;
  its first checkpoint writes manifest v2.
- Replay raises each table's `next_sequence` above every replayed `RowId`.
- Replaying a `CreateTable` for a table the manifest does not name creates an empty authority
  component at that timestamp.

### WAL retention

- A segment is deleted only when every component's `replay_from` is at or past its last record.
- Authorities and the system component are never `rebuild-required`: when they hold back
  retention, the checkpointer checkpoints them. A **derived** representation that falls far
  behind is rewritten as `rebuild-required` before any segment it needs is deleted.
- Checkpoint frequency follows WAL volume.

### Storage I/O

Buffered I/O through an extended `Vfs` (`read_at`, `sync_data`, directory sync, a random
source) with a `std::fs` adapter and a decoded-block cache; `SimVfs` stays the deterministic
crash model, plus process-kill tests on a real file system. No `mmap`; direct I/O only after
measurement.

### What no longer holds

- ADR-0002: one full checkpoint of the whole state; deleting segments "covered by the
  checkpoint"; replay contiguity from `checkpoint_ts + 1` (now the minimum `replay_from + 1`).
  Re-persisting after recovery stays (step 4).
- ADR-0012: a manifest naming exactly one checkpoint; bootstrap now writes a manifest v2 with
  an empty system component; orphan cleanup by file id (above).

## Alternatives considered

- **XOR payload masking:** same protection, per-byte cost.
- **Frame sequence numbers only:** do not stop a crafted frame.
- **Direct I/O or `mmap` first:** more work before measurement; `mmap` needs `unsafe`.

## Consequences

- Recovery handles components at different points; tests cover every mix.
- Format 1 databases open and are rewritten to format 2 at their first checkpoint.

## Amendments (Phase 13a spec, 2026-11-03)

Manifest part accepted with these clarifications ([Phase 13a spec](../archive/phases/phase-13a-manifest-v2-and-recovery-v2.md)):

1. **Id lease:** `next_file_id` is the end of a lease of `FILE_ID_LEASE` ids, extended by a
   manifest write before any id beyond it is used; hence every id-named file has an id below
   some durable manifest's `next_file_id`, unreferenced ids below it are orphans, and ids at or
   above it are reported and left. Recovery's allocations start above the highest id on disk.
2. **Orphan deletion runs at recovery only**, after a manifest that recovery wrote, and not
   while a manifest numbered above the chosen one exists (then the orphans are reported and kept
   until the next recovery). At runtime, cleanup deletes only files retired by their owners.
3. **Full-snapshot manifests** (one new `MANIFEST-n` per install; no edit log), as ADR-0012.
4. **Id-named files are written in place**, synced, and made reachable only by a manifest.
5. **Catalog history** = the catalog records with `commit_ts ≤` the system component's
   `replay_from`, encoded with the WAL record codec; replayed catalog records at or below it are
   checked against it.
6. **Carry-forward:** a table component unchanged since its `replay_from` keeps its files and its
   entry's `replay_from` is raised by the checkpoint.
7. In Phase 13 every derived representation is listed as `rebuild-required` (persisted
   representations arrive in Phase 14).
8. **Row-level validation at recovery** reads the recovering authority at `commit_ts − 1`; no
   full state is built.
9. **Operator option** `InvalidRecordPolicy::StopBefore` (ADR-0017 amendment 8's follow-up),
   with the WAL suffix moved to `lost-*.wal` after the re-persist; default `Fail`.
10. **Replay streams** one segment at a time.
11. A format 1 database always gets a format 2 manifest at its first recovery (forced
    re-persist), after which its P0 files are deleted.
12. The storage kind of a table is recorded in `CreateTable` (`kind_version` 2) from Phase 13b on; version 1 records mean the reference authority ([Phase 13b spec](../archive/phases/phase-13b-lsm-row-store.md)).
13. A CRC-valid manifest with an unknown format byte, entry kind or `kind_version` is
    unsupported: recovery fails with `Unsupported` instead of falling back past a manifest a
    newer binary wrote (Phase 13a code review of item 1).

### Amendment note (Phase 13b work item 9, 2026-11-03)

"When authorities hold back retention, the checkpointer checkpoints them" (WAL retention) is read
for LSM tables as: a checkpoint flushes an LSM memtable once its table holds back
`checkpoint_wal_bytes / 2` of WAL (and in the cases ADR-0014 amendment 13 lists); below that the
memtable stays in the WAL and the table's `replay_from` stays below the manifest's
`checkpoint_ts`. With the checkpoint task the WAL held back for LSM memtables stays below `1.5 ×
checkpoint_wal_bytes` plus a segment. Carry-forward (amendment 6) raises `replay_from` only for
components whose ticket does not keep the WAL. Decided by agent judgment (delegated
2026-11-02), [Phase 13b spec](../archive/phases/phase-13b-lsm-row-store.md) "Write amplification with
checkpoints".

### Amendment note (Phase 14 spec, 2026-11-03)

Persisted derived components (manifest entry kind 5, ADR-0022 as amended) hold the WAL:
`min_replay_from` covers the system, table and persisted derived components; `rebuild-required`
(kind 4) stays the only state that does not hold it. A changed, attached representation is
rewritten once it holds back `max(checkpoint_wal_bytes / 2, F)` of WAL (`F` its file's length),
so with the checkpoint task the WAL it holds stays below `max(1.5 × checkpoint_wal_bytes, F +
checkpoint_wal_bytes)` plus a segment and the frames in flight; a representation not attached at
a checkpoint becomes `rebuild-required` at that install. A stalled committer's help checkpoint
(no executor, ADR-0014 amendment 12) never writes a representation file: it keeps the entry
while it holds back less than `2 × max(checkpoint_wal_bytes / 2, F)` of WAL and turns it
`rebuild-required` from there, releasing that WAL (code review of Phase 14 item 6, M1). Decided
by agent judgment (delegated 2026-11-02), [Phase 14
spec](../archive/phases/phase-14-persisted-representations.md).

### Amendment note (Phase 19, 2026-11-14)

The P0 upgrade ("Upgrade and replay details", first rule, and amendment 11) was removed in Phase
19 by decision D2 ([P2 plan](../archive/p2-plan.md), "Decisions"; [Phase 19
spec](../archive/phases/phase-19-engine-decomposition.md)): manifest v1, P0 checkpoints and WAL format 1
are no longer read. `open` refuses such a database with `Unsupported` naming the file and its
format (the manifest checked first), and `create` refuses its directory as one holding data; no
file is removed. A format 2 header whose format byte is corrupted to 1 stays `WalCorrupted`, and
format 1 segments covered by every component of a database upgraded earlier are not read. The
entry types keep `file` optional (no manifest format change).

### Amendment note (Phase 25a spec, accepted 2026-11-19)

Amendment 2's "orphan deletion runs at recovery only" gains one runtime case
([Phase 25 spec](../archive/phases/phase-25-column-format-v2-and-projections-retired.md), item A1; P2
decision log row 22).

- **When.** A recovery that wrote no manifest, and saw no manifest numbered above the chosen
  one, reports its orphans as kept. It also **freezes their names**.
- **What runs.** At the process's first successful checkpoint `install` (not at
  `extend_lease`), the checkpointer deletes **only those frozen names**. Before deleting, it
  re-checks each name: not referenced by the current manifest, not `stranded`, still id-named
  and below `min(next_file_id, first_id, chosen_next_file_id)`.
- **Why the set is frozen.** The set is never recomputed at runtime. Runtime cleanup still
  deletes only the files that their owners retired. A fresh scan at an install would see the
  runs that this process's compactions retired from the chosen manifest. Those runs are no
  longer referenced by the new manifest, but live readers' roots still hold them, so deleting
  them would break README invariant 6 and ADR-0015's readable old roots. The frozen names
  belong to no in-memory owner: recovery loaded only the chosen manifest's files. LevelDB keeps
  the same rule: its obsolete-file removal spares `pending_outputs_` and every file of every
  live version (`db/db_impl.cc`).
- **Retries.** The deferred set is kept until a scan actually runs: an install while deletions
  are suspended keeps it. A checkpoint with nothing else to install installs a copy of the
  current manifest while the set waits, so the scan runs at the process's first checkpoint.
  The scan itself is attempted once (Phase 25a review of items A1–A2, M1): a failed delete drops
  the remaining names, which the next recovery reports again, and does not suspend the general
  deletions, since the frozen names belong to no manifest a restart could choose.

## Amendments (ADR audit, 2026-11-26)

Every ADR was checked against the code on `main` and against later ADRs (P2 decision log row 72).
The body above is unchanged. What it says that is no longer true:

- The engine writes and reads only WAL segment format 6 and payload format 6; formats 1–5 are refused; the frame header adds `synced_through` (ADR-0023 decision 5).
- Manifest v2 with full-snapshot manifests and "no edit log" is replaced by the manifest v8 edit log; v2–v7 are refused (ADR-0036).
- Persisted representation components are bitmap indexes only; ordered indexes live in the table component (ADR-0035, ADR-0029 decision 1).
- Runtime cleanup removes manifests first and does not list the directory (ADR-0036 decisions 2 and 6).
- The `Vfs` also has the lock, `exists`, export and preallocation (ADR-0038).
- Still holds: components with `replay_from`, the `next_file_id` lease, the recovery steps, no `mmap`, the decoded-block cache.

## Amendments (Phase 29a, 2026-11-26)

### 2026-11-26, Phase 29a: manifests

One typed error replaces per-version recognition ([Phase 29a
spec](../archive/phases/phase-29a-deletion.md), "Format check"; ADR-0036's amendment of the same date).
The "Amendment note (Phase 19, 2026-11-14)" no longer holds for manifests and manifest-less
directories:

- A manifest of format 1 (or any format byte 1–7 or above 8) is refused with
  `Error::UnsupportedFormat { kind: FormatKind::Manifest, found, expected: 8 }` on its magic
  alone, with no CRC check. **An older manifest magic 1–7 is never a fallback and never a
  leftover**: `create` refuses the directory (`DatabaseExists`) and deletes nothing. Format
  byte 0 keeps the CRC-first rule (a torn file unless its CRC is valid; ADR-0036's amendment
  says why).
- Without a valid manifest, `open` refuses a directory that holds data (`holds_data`: a P0
  checkpoint name above timestamp 0, a `.seg` leftover, a WAL segment that holds data) with
  `ManifestMissing`; the P0-specific `Unsupported` texts (`legacy_database`) are gone. `create`
  refuses it with `DatabaseExists`, as before.

### 2026-11-26, Phase 29a: WAL segments and record payloads

One classifier of a segment's first bytes replaces per-version recognition ([Phase 29a
spec](../archive/phases/phase-29a-deletion.md), "Format check"; `wal::classify`,
`wal::segment_format_error`). Every reader runs it before the name and contiguity checks:

- Magic, format byte 6, a valid 28-byte header CRC: current, read as before.
- Magic, format byte 2–5 or above 6 with a valid header CRC, or format byte 1 (a P0 header,
  16 bytes, no CRC): `Error::UnsupportedFormat { kind: FormatKind::WalSegment, found,
  expected: 6 }`, whatever follows the header (never a torn tail), and the segment holds data
  for `holds_data` (a P0 one if any byte after byte 16 is non-zero). The Phase 19 note's "a
  format 2 header whose format byte is corrupted to 1 stays `WalCorrupted`" no longer holds:
  it is `UnsupportedFormat { found: 1 }`; refused either way.
- Anything else (no magic, a bad header CRC, format byte 0): invalid, torn or `WalCorrupted`
  as before.
- `replay_bytes` runs the classifier on every segment the replay will read, before recovery
  writes anything; the "older format after a newer one" corruption check is gone.
- The WAL reader checks a CRC-valid frame's payload format byte at both decode sites (a frame
  and the torn-group scan) and refuses any value but 6 with
  `UnsupportedFormat { kind: FormatKind::RecordPayload, .. }` (before: `WalCorrupted` or
  `Unsupported`). The frame pre-filter no longer filters on the payload format, so a CRC-valid
  frame of any payload format holds data.
- WAL formats 1–5 and payload formats 1–5 have no constant, encoder or reason string left.

### 2026-12-09, ISS-0144

WAL segment preallocation (`DurableConfig::preallocate = true`) now sizes segments adaptively when
`segment_size > 1 MiB` (`ADAPTIVE_MIN_SEGMENT_SIZE = 1024 * 1024`):

- **Ramp-up schedule.** A newly opened `WalWriter` preallocates its initial active segment and
  first spare at `1 MiB` (`2 MiB` total WAL instead of `2 × segment_size`, cutting fresh small-DB
  default WAL footprint from `32 MiB` to `2 MiB`). Each rollover promotes the next segment (using
  the promoted spare's actual file length for `current_segment_size`) and monotonically doubles
  `next_segment_size` (`1 → 2 → 4 → 8 → ... → segment_size`, capped at `segment_size`).
- **Invariants preserved.** Every preallocated segment is still zero-filled and synced before use
  (zero commit-path size-growth `sync_data`), `WalReader` already accepts heterogeneous segment
  lengths, and configurations with `preallocate == false` or `segment_size <= 1 MiB` keep exact
  fixed sizing.

